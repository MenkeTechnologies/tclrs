//! `proc`, `return` and `global` — procedures and their scope.
//!
//! ## How a Tcl procedure maps onto fusevm's calling convention
//!
//! A procedure's body is compiled into the enclosing chunk's op stream, behind
//! a `Op::Jump` that steps over it, and registered with
//! `ChunkBuilder::add_sub_entry(name_idx, entry_ip)`. `Op::Call(name_idx, n)`
//! resolves that entry through `Chunk::find_sub`, pushes a `Frame` whose
//! `stack_base` is `stack.len() - n`, and jumps to it; the `n` argument values
//! the call site pushed are therefore sitting at the base of the new frame.
//! The prologue moves them into the frame's slots with `Op::SetSlot(n-1)` down
//! to `Op::SetSlot(0)` — reverse order, since the last argument is on top.
//! `Op::ReturnValue` pops the frame, truncates the stack back to `stack_base`
//! (which discards anything the body left behind) and pushes the result, so a
//! call is a net `1 - n` on the caller's stack depth.
//!
//! Frame slots are what give a procedure its own variables: fusevm allocates a
//! fresh `Vec` of them per call, so locals neither leak into the globals nor
//! collide with an outer activation of the same recursive procedure. Only
//! names declared with `global` bypass the slots, compiling to
//! `Op::GetVar`/`Op::SetVar`, which address the VM's global table directly.
//!
//! Because the count of formal parameters is fixed but a call may pass fewer,
//! the *call site* does the adapting: it pushes a constant for each defaulted
//! parameter the caller omitted and folds any surplus arguments into the
//! variadic `args` list. The callee then always receives exactly one value per
//! formal parameter, which is what makes the fixed prologue above correct.
//!
//! ## A `proc` that is not at the script's top level
//!
//! Everything above needs the callee's name and signature while the *caller* is
//! being compiled. A `proc` inside an `if`, a loop or another procedure's body
//! does not supply them: in tclsh the command starts answering when the
//! defining code runs, and not before. Measured against tclsh 9.0.4:
//!
//! ```text
//! if {0} {proc f {} {}} ; f       → invalid command name "f"
//! if {1} {proc f {} {}} ; f       → runs
//! proc f {} {return one}
//! if {1} {proc f {} {return two}} ; f   → two
//! if {1} {proc f {a b} {}} ; f 1   → wrong # args: should be "f a b"
//! proc outer {} {proc inner {} {…}}     → `inner` exists only after `outer` ran
//! ```
//!
//! So the body is compiled where it stands — behind a jump, with the same
//! prologue, reaching the same tiers — and the *name* is bound separately, by
//! [`ext::PROC_DEFINE`], when control reaches the `proc` command. A call to a
//! name bound that way is [`ext::DYN_CALL`], which resolves in the run-time
//! command table and does the argument adapting the compiler would have done.
//!
//! Compile-time resolution is untouched by any of this. A `proc` at the
//! script's top level still registers a `Chunk` sub-entry, its calls are still
//! `Op::Call(name_idx, n)` with the actuals arranged by the call site, and
//! `bench/counted_loop_proc.tcl` still trace-compiles. The run-time path is
//! reached only for a name whose definition is conditional, which the compiler
//! learns in its first pass (see [`crate::compiler::compile`]).

use std::collections::HashMap;
use std::sync::Arc;

use fusevm::{Frame, Op, Value, VM};

use crate::cmd_namespace::{ensemble_call, resolve, tail, EnsembleCall, EnsembleTarget, Link};
use crate::compiler::{ext, literal_value, CompileError, Compiler, Scope};
use crate::list;
use crate::parser::{Script, Word};
use crate::runtime::{to_tcl_string, Shared, TclError};

/// One formal parameter of a procedure.
#[derive(Clone, PartialEq, Eq)]
pub struct Param {
    pub name: String,
    /// The value used when the caller omits this argument.
    pub default: Option<String>,
}

/// A procedure's formal argument list.
#[derive(Clone, PartialEq, Eq)]
pub struct Signature {
    /// Every formal parameter, including the trailing `args` when `variadic`.
    pub params: Vec<Param>,
    /// The last formal is named `args`, so surplus actuals collect into it.
    pub variadic: bool,
    /// The fewest actual arguments the procedure accepts. `proc(n)`: a
    /// defaulted parameter followed by a non-defaulted one is required all the
    /// same, so this is one past the last parameter without a default.
    pub required: usize,
    /// The body's source text, for `info body`, or `None` when the definition
    /// computed it (`proc p {} $b`) — there is no text then, only a value the
    /// run produced.
    ///
    /// Kept on the signature rather than in a table of its own because the two
    /// are collected in the same walk and published through the same
    /// `crate::runtime::note_procs`: one record per procedure, so a name
    /// cannot have a signature and no body by accident.
    pub body: Option<String>,
}

impl Signature {
    /// Formal parameters that take one actual argument each — everything but
    /// the trailing `args`.
    pub fn fixed(&self) -> usize {
        self.params.len() - usize::from(self.variadic)
    }

    /// The usage line Tcl reports for a call with the wrong argument count.
    pub fn usage(&self, name: &str) -> String {
        let mut out = name.to_string();
        for (i, p) in self.params.iter().enumerate() {
            out.push(' ');
            if self.variadic && i + 1 == self.params.len() {
                out.push_str("?arg ...?");
            } else if p.default.is_some() {
                out.push('?');
                out.push_str(&p.name);
                out.push('?');
            } else {
                out.push_str(&p.name);
            }
        }
        out
    }
}

/// Parse a `proc` argument specifier: a list whose elements are either a
/// parameter name or a two-element `{name default}` list.
pub fn parse_signature(spec: &str) -> Result<Signature, String> {
    let mut params: Vec<Param> = Vec::new();
    for element in list::split(spec)? {
        let fields = list::split(&element)?;
        let param = match fields.as_slice() {
            [name] => Param {
                name: name.clone(),
                default: None,
            },
            [name, default] => Param {
                name: name.clone(),
                default: Some(default.clone()),
            },
            [] => return Err("argument with no name".to_string()),
            _ => {
                return Err(format!(
                    "too many fields in argument specifier \"{element}\""
                ))
            }
        };
        if param.name.is_empty() {
            return Err("argument with no name".to_string());
        }
        // Scanned left to right, as `TclCreateProc` does: whichever of an array
        // element's `(` and a namespace separator comes first decides the
        // refusal.
        let bytes = param.name.as_bytes();
        for (i, byte) in bytes.iter().enumerate() {
            if *byte == b'(' && param.name.ends_with(')') {
                return Err(format!(
                    "formal parameter \"{}\" is an array element",
                    param.name
                ));
            }
            if bytes[i..].starts_with(b"::") {
                return Err(format!(
                    "formal parameter \"{}\" is not a simple name",
                    param.name
                ));
            }
        }
        params.push(param);
    }

    let variadic = params.last().is_some_and(|p| p.name == "args");
    let fixed = params.len() - usize::from(variadic);
    let required = params[..fixed]
        .iter()
        .rposition(|p| p.default.is_none())
        .map_or(0, |i| i + 1);

    Ok(Signature {
        params,
        variadic,
        required,
        // The spec is all this function is given; the body is attached by
        // whoever has it — [`prescan`] and `Compiler::cmd_proc`.
        body: None,
    })
}

/// Collect the signature of every procedure the script's own commands define,
/// before any of them is compiled. A procedure body may then call one defined
/// further down — which Tcl allows, since the name is only looked up when the
/// call runs. Malformed definitions are skipped here and reported when the
/// `proc` command itself is compiled.
pub fn prescan(procs: &mut HashMap<String, Signature>, script: &Script) {
    for cmd in &script.commands {
        let [head, name, spec, body] = cmd.words.as_slice() else {
            continue;
        };
        if head.as_literal().map(crate::names::canonical) != Some("proc") {
            continue;
        }
        // A computed word of any of the three makes the whole definition a
        // command run as the list its words make (`Compiler::eval_rebuilt`), so
        // it binds its name when it runs and its calls look the name up then.
        let (Some(name), Some(spec), Some(body)) =
            (name.as_literal(), spec.as_literal(), body.as_literal())
        else {
            continue;
        };
        if let Ok(mut sig) = parse_signature(spec) {
            // The body's source text, which `info body` answers with.
            sig.body = Some(body.to_string());
            // Filed under the key a call resolves to, so `proc ::f` is `f`;
            // `Compiler::ns_proc` files the definition the same way.
            let fqn = crate::cmd_namespace::resolve("::", name);
            procs.insert(crate::cmd_namespace::store_key(&fqn).to_string(), sig);
        }
    }
}

// ── the run-time command table ───────────────────────────────────────────

/// A procedure whose name was bound while the script was running.
///
/// The entry point is an op index, which only means anything inside the chunk it
/// was taken from — so the chunk itself is recorded with it, as a handle that can
/// still be *run*. A nested `eval` runs a chunk of its own; a procedure defined
/// in one has an entry point that indexes nothing in the other, and jumping to it
/// would run whichever op happens to sit at that index. Holding the chunk is what
/// turns that from a miss into a call: see [`enter_elsewhere`].
///
/// `Chunk::op_hash` is `#[serde(skip)]`, so it is 0 for every chunk an
/// ahead-of-time binary deserialized: [`chunk_key`] keeps the op count alongside
/// it so that the "is this the running chunk?" test is not resting on one field
/// that can be zero.
#[derive(Clone)]
pub(crate) struct RuntimeProc {
    chunk: Arc<fusevm::Chunk>,
    entry: usize,
    /// Whether the chunk was compiled for a view, where a bare name is not a
    /// global ([`crate::runtime::NO_VIEW`]).
    projected: bool,
    sig: Signature,
}

impl RuntimeProc {
    /// The `proc` command that defines this procedure as `name`; `None` when its
    /// body's text was not kept.
    pub(crate) fn source(&self, name: &str) -> Option<String> {
        let params: Vec<String> = self
            .sig
            .params
            .iter()
            .map(|p| match &p.default {
                Some(default) => list::join(&[&p.name, default]),
                None => list::join(&[&p.name]),
            })
            .collect();
        let body = self.sig.body.as_deref()?;
        Some(list::join(&["proc", name, &list::join(&params), body]))
    }
}

pub(crate) type ChunkKey = (u64, usize);

pub(crate) fn chunk_key(chunk: &fusevm::Chunk) -> ChunkKey {
    (chunk.op_hash, chunk.ops.len())
}

/// The name a procedure is filed under: the qualified name with no leading
/// `::`, which is how [`crate::cmd_namespace::store_key`] spells one everywhere
/// else in this crate.
///
/// A definition writes `proc ::tk::ScreenChanged` and a caller writes
/// `tk::ScreenChanged` or `::tk::ScreenChanged`; all three name one procedure, so
/// all three have to reach one key.
fn table_key(name: &str) -> &str {
    crate::cmd_namespace::store_key(name)
}

/// [`ext::PROC_DEFINE`]: bind `name` to the body at `entry`, as the `proc`
/// command that is running says to.
///
/// The argument list arrives as the text the script wrote, and is parsed here
/// rather than carried as a structure, because this is the one place a
/// signature is needed at run time and the text is already a chunk constant.
/// It parsed once at compile time, which is where a malformed one is reported;
/// the refusal is repeated rather than assumed away.
pub(crate) fn define_op(interp: &Shared, vm: &mut VM) -> Result<(), TclError> {
    let entry = vm.pop();
    let body = to_tcl_string(&vm.pop());
    let spec = to_tcl_string(&vm.pop());
    let name = to_tcl_string(&vm.pop());
    // A `proc` inside a method body defines a command of the object's
    // namespace, which the body's own namespace stands for.
    let name = interp
        .lock()
        .expect("interpreter lock")
        .oo
        .method_command(&name)
        .unwrap_or(name);
    let entry = match entry {
        Value::Int(n) if n >= 0 && (n as usize) < vm.chunk.ops.len() => n as usize,
        other => {
            return Err(TclError::plain(format!(
                "procedure \"{name}\" has no body at {}",
                to_tcl_string(&other)
            )))
        }
    };
    let mut sig = parse_signature(&spec).map_err(TclError::plain)?;
    sig.body = Some(body);
    crate::coro::displace(interp, &crate::cmd_namespace::resolve("::", &name));
    let mut state = interp.lock().expect("interpreter lock");
    let chunk = running_chunk(&state, vm);
    let defined = RuntimeProc {
        chunk,
        entry,
        projected: state.view.is_some(),
        sig,
    };
    state.commands.insert(table_key(&name).to_string(), defined);
    drop(state);
    // `proc` itself evaluates to the empty string.
    vm.push(Value::Str(std::sync::Arc::new(String::new())));
    Ok(())
}

/// A handle to the chunk the calling VM is running.
///
/// The interpreter records it on the way in ([`crate::runtime::State::running`]),
/// so the ordinary answer is a handle to the same allocation and costs a
/// reference count. The copy below is the fallback for a VM whose chunk the
/// interpreter never saw — nothing in this crate produces one, and a wrong
/// entry point would run arbitrary ops, so the identity is checked rather than
/// assumed.
fn running_chunk(state: &crate::runtime::State, vm: &VM) -> Arc<fusevm::Chunk> {
    match state.running.last() {
        Some(chunk) if chunk_key(chunk) == chunk_key(&vm.chunk) => Arc::clone(chunk),
        _ => Arc::new(vm.chunk.clone()),
    }
}

/// [`ext::DYN_CALL`]: the operands are the script line, the command name and
/// then the arguments, in the order the compiler pushed them.
///
/// The line rides on the stack because the failures this op can produce are the
/// ones the compiler used to decide, and those are *located* — dropping the line
/// would turn `(file "x.tcl" line 7)` into a message with no place, which a
/// differential test against tclsh would notice.
pub(crate) fn call_op(interp: &Shared, vm: &mut VM, argc: u8) -> Result<(), TclError> {
    let mut values = Vec::with_capacity(argc as usize);
    for _ in 0..argc {
        values.push(vm.pop());
    }
    values.reverse();
    let line = match values.first() {
        Some(Value::Int(n)) => *n as usize,
        _ => 0,
    };
    let written = to_tcl_string(&values[1]);
    // A call written inside a namespace carries the namespace in front of the
    // name (`crate::compiler::Compiler::call_runtime_scoped`), because the
    // name resolves there first: `TclGetNamespaceForQualName`'s two steps.
    let (ns, name) = match written.split_once(crate::oo::NS_MARK) {
        Some((ns, name)) => (Some(crate::oo::current_ns(interp, ns)), name),
        None => (None, written.as_str()),
    };
    let args = &values[2..];
    // A call a method body's compiler resolved to a procedure of the body's
    // namespace reaches the one the body defined in its object's namespace.
    let mapped = if name.contains(crate::oo::METHOD_NS_KEY) {
        interp
            .lock()
            .expect("interpreter lock")
            .oo
            .method_command(name)
    } else {
        None
    };
    let name = mapped.as_deref().unwrap_or(name);
    if let Some(ns) = ns
        .as_deref()
        .filter(|ns| *ns != "::" && !name.starts_with("::"))
    {
        let scoped = format!("{ns}::{name}");
        if let Some(p) = defined_proc(interp, &scoped) {
            return dispatch(interp, vm, name, args, line, Some(p), ns.into());
        }
    }
    // A namespace on the path of the one the call was written in.
    let found = through_path(interp, ns.as_deref(), name);
    if let Some(p) = found.as_deref().and_then(|fqn| defined_proc(interp, fqn)) {
        return dispatch(interp, vm, name, args, line, Some(p), ns.as_deref());
    }
    let name = found.as_deref().unwrap_or(name);
    let defined = defined_proc(interp, name);
    if defined.is_none() {
        // An object's errors are raised while it runs, so like every other
        // run-time failure they carry no line.
        if let Some(outcome) = object_command(interp, vm, name, ns.as_deref(), args) {
            vm.push(outcome?);
            return Ok(());
        }
        // A name that reached no built-in command when the chunk was compiled and
        // does now, `rename` having given it to one.
        if reaches_builtin(interp, ns.as_deref(), name) {
            let mut words = vec![Value::Str(Arc::new(name.to_string()))];
            words.extend_from_slice(args);
            let declared = crate::cmd_scope::running_declared(vm);
            return as_script(interp, vm, &words, Some(&declared));
        }
    }
    dispatch(interp, vm, name, args, line, defined, ns.as_deref())
}

/// The value of the procedure `p` called with `actuals` — one value per formal
/// parameter, as [`actuals`] arranges them — from `level`, run to its end before this
/// returns, on a VM of its own over the chunk the body was compiled into.
pub(crate) fn call_compiled(
    interp: &Shared,
    p: &RuntimeProc,
    level: i64,
    actuals: Vec<Value>,
) -> Result<Value, TclError> {
    crate::runtime::call_in_chunk(interp, &p.chunk, p.entry, p.projected, level, actuals)
}

/// Run the command `words` spells and answer its value, synchronously: an
/// object, a procedure, a built-in command or a foreign one. `ns` is the
/// namespace the command name resolves from first.
pub(crate) fn call_words_sync(
    interp: &Shared,
    vm: &mut VM,
    words: &[Value],
    ns: Option<&str>,
) -> Result<Value, TclError> {
    call_sync(interp, vm, words, ns, None)
}

/// [`call_words_sync`], a built-in command running against the frame `vm`'s running
/// command stands in where `declared` gives that frame's declarations.
pub(crate) fn call_sync(
    interp: &Shared,
    vm: &mut VM,
    words: &[Value],
    ns: Option<&str>,
    declared: Option<&str>,
) -> Result<Value, TclError> {
    let Some((first, args)) = words.split_first() else {
        return Ok(Value::Str(Arc::new(String::new())));
    };
    let mut name = to_tcl_string(first);
    let mut words = words.to_vec();
    if let Some(found) = through_path(interp, ns, &name) {
        words[0] = Value::Str(Arc::new(found.clone()));
        name = found;
    }
    if let Some(outcome) = object_command(interp, vm, &name, ns, args) {
        return outcome;
    }
    match defined_proc(interp, &name) {
        Some(p) => {
            let actuals = actuals(&name, &p.sig, args).map_err(TclError::plain)?;
            crate::runtime::with_written_back(interp, vm, |interp| {
                crate::levels::called_as(words.to_vec());
                call_compiled(interp, &p, crate::levels::caller_level(), actuals)
            })
        }
        None if reaches_builtin(interp, ns, &name) => {
            as_script(interp, vm, &words, declared)?;
            Ok(vm.pop())
        }
        None => match foreign(interp, vm, &name, args) {
            Ok(()) => Ok(vm.pop()),
            Err(e) => unknown(interp, vm, ns, &name, args, e),
        },
    }
}

/// Resume the coroutine, or run the command of the object system, that `name`
/// reaches; `None` when it reaches neither.
fn object_command(
    interp: &Shared,
    vm: &mut VM,
    name: &str,
    ns: Option<&str>,
    args: &[Value],
) -> Option<Result<Value, TclError>> {
    crate::coro::try_resume(interp, vm, name, ns, args)
        .or_else(|| crate::cmd_interp::try_alias(interp, vm, name, ns, args))
        .or_else(|| crate::oo::try_dispatch(interp, vm, name, ns, args))
}

/// The command of a namespace on `ns`'s path that `name` reaches.
fn through_path(interp: &Shared, ns: Option<&str>, name: &str) -> Option<String> {
    let state = interp.lock().expect("interpreter lock");
    state.ns.on_path(ns.unwrap_or("::"), name)
}

/// Hand the call `name args`, which failed with `e`, to the `unknown` handler of
/// the namespace `ns` it was written in when it failed for want of a command
/// (`TEOV_NotFound`, `generic/tclBasic.c`).
fn unknown(
    interp: &Shared,
    vm: &mut VM,
    ns: Option<&str>,
    name: &str,
    args: &[Value],
    e: TclError,
) -> Result<Value, TclError> {
    if e.msg != format!("invalid command name \"{name}\"") {
        return Err(e);
    }
    let handler = {
        let state = interp.lock().expect("interpreter lock");
        state.ns.unknown_handler(ns.unwrap_or("::"))
    };
    let Some(handler) = handler else {
        return Err(e);
    };
    let text = |s: String| Value::Str(Arc::new(s));
    let words: Vec<Value> = handler
        .into_iter()
        .chain([name.to_string()])
        .map(text)
        .chain(args.iter().cloned())
        .collect();
    let declared = crate::cmd_scope::running_declared(vm);
    call_sync(interp, vm, &words, ns, Some(&declared))
}

/// The command a call to the ensemble `name` runs, asking its `-unknown` handler
/// about a subcommand it does not have (`EnsembleUnknownCallback`,
/// `generic/tclEnsemble.c`). `None` when `name` is not an ensemble.
fn ensemble_target(
    interp: &Shared,
    vm: &mut VM,
    name: &str,
    args: &[Value],
) -> Result<Option<EnsembleTarget>, TclError> {
    let text: Vec<String> = args.iter().map(to_tcl_string).collect();
    let look = |reparse| {
        let state = interp.lock().expect("interpreter lock");
        ensemble_call(&state.ns, name, &text, reparse).map_err(TclError::plain)
    };
    let (handler, leading) = match look(false)? {
        Some(EnsembleCall::Unknown { handler, leading }) => (handler, leading),
        Some(EnsembleCall::Run(target)) => return Ok(Some(target)),
        None => return Ok(None),
    };
    let noted = |e: TclError, note: &str| {
        let info = format!("{}\n    {note}", e.error_info().0);
        let info = crate::errinfo::preset(info, e.info.as_deref());
        TclError {
            info: Some(Box::new(info)),
            ..e
        }
    };
    let words: Vec<Value> = handler
        .iter()
        .map(|w| Value::Str(Arc::new(w.clone())))
        .collect();
    let declared = crate::cmd_scope::running_declared(vm);
    let answer = match call_sync(interp, vm, &words, None, Some(&declared)) {
        Ok(answer) => answer,
        Err(e) => {
            let code = match e.visible_code() {
                crate::runtime::TCL_ERROR => {
                    return Err(noted(e, "(ensemble unknown subcommand handler)"))
                }
                crate::runtime::TCL_RETURN => "return".to_string(),
                crate::runtime::TCL_BREAK => "break".to_string(),
                crate::runtime::TCL_CONTINUE => "continue".to_string(),
                other => other.to_string(),
            };
            let mut bad = TclError::plain(format!(
                "unknown subcommand handler returned bad code: {code}"
            ));
            bad.errorcode = Some("TCL ENSEMBLE UNKNOWN_RESULT".to_string());
            let note = format!(
                "result of ensemble unknown subcommand handler: {}",
                list::join(&handler)
            );
            return Err(noted(bad, &note));
        }
    };
    let prefix = list::split(&to_tcl_string(&answer)).map_err(|e| {
        noted(
            TclError::plain(e),
            "while parsing result of ensemble unknown subcommand handler",
        )
    })?;
    if !prefix.is_empty() {
        return Ok(Some(EnsembleTarget::new(
            prefix,
            &text,
            leading,
            &text[leading],
        )));
    }
    Ok(match look(true)? {
        Some(EnsembleCall::Run(target)) => Some(target),
        _ => None,
    })
}

/// Evaluate the command `words` spells where `vm`'s running command stands, its
/// name resolving from the namespace `ns` first.
pub(crate) fn call_in_place(
    interp: &Shared,
    vm: &mut VM,
    words: &[Value],
    ns: &str,
) -> Result<Value, TclError> {
    let name = to_tcl_string(&words[0]);
    let scoped = crate::cmd_namespace::resolve(ns, &name);
    let mut words = words.to_vec();
    let known = interp
        .lock()
        .expect("interpreter lock")
        .ns
        .command(&scoped)
        .is_some();
    if ns != "::" && (known || defined_proc(interp, &scoped).is_some()) {
        words[0] = Value::Str(Arc::new(scoped));
    }
    let declared = crate::cmd_scope::running_declared(vm);
    run_words(interp, vm, &words, Some(&declared), false)?;
    Ok(vm.pop())
}

/// Call the command `name` with `args`, resolving it in the run-time table and
/// then outside it — the resolution both run-time call ops share.
///
/// `line` is the call site's, for the failures that would otherwise have no
/// place: `invalid command name`, `wrong # args`. A failure raised *inside* a
/// procedure's body carries its own and keeps it.
pub(crate) fn invoke(
    interp: &Shared,
    vm: &mut VM,
    name: &str,
    args: &[Value],
    line: usize,
) -> Result<(), TclError> {
    let defined = defined_proc(interp, name);
    dispatch(interp, vm, name, args, line, defined, None)
}

/// Whether `name`, written in namespace `ns`, reaches a built-in command: by the
/// command's own name while that has not been renamed or deleted, or by a name
/// `rename` gave it.
fn reaches_builtin(interp: &Shared, ns: Option<&str>, name: &str) -> bool {
    use crate::cmd_namespace::resolve;
    let state = interp.lock().expect("interpreter lock");
    let global = resolve("::", name);
    if crate::names::is_command(name) && !state.ns.is_gone(&global) {
        return true;
    }
    ns.map(|ns| resolve(ns, name))
        .into_iter()
        .chain([global])
        .any(|fqn| state.ns.builtin_aliases.contains_key(&fqn))
}

/// What the interpreter's run-time command table holds for `name`.
///
/// The lock is taken and released here rather than held across the call, because
/// entering the body runs arbitrary Tcl — which may define another procedure or
/// `eval` a script, and both of those want this same lock.
pub(crate) fn defined_proc(interp: &Shared, name: &str) -> Option<RuntimeProc> {
    let state = interp.lock().expect("interpreter lock");
    state.commands.get(table_key(name)).cloned()
}

/// The signature of the procedure `name` names when written in namespace `here`,
/// as `TclFindProc` (`generic/tclProc.c`) finds it: `Tcl_FindCommand`'s
/// two-step search — `here`, then the root for a name not written absolute —
/// and an imported command followed to its origin. `None` when the name reaches
/// no procedure.
/// Where `p`'s body starts: its chunk, as [`chunk_key`] names it, and the
/// entry point in that chunk.
pub(crate) fn body_of(p: &RuntimeProc) -> (ChunkKey, usize) {
    (chunk_key(&p.chunk), p.entry)
}

pub(crate) fn find_proc(interp: &Shared, here: &str, name: &str) -> Option<Signature> {
    use crate::cmd_namespace::resolve;
    let state = interp.lock().expect("interpreter lock");
    let mut candidates = vec![resolve(here, name)];
    if !name.starts_with("::") && here != "::" {
        candidates.push(resolve("::", name));
    }
    candidates.into_iter().find_map(|fqn| {
        let origin = state
            .ns
            .command(&fqn)
            .map_or(fqn.as_str(), |entry| entry.origin.as_str());
        state.commands.get(table_key(origin)).map(|p| p.sig.clone())
    })
}

/// The line a failure raised by a call op should report as `(file "…" line N)`,
/// or `None` for "no file location".
///
/// tclsh's `(file …)` names the TOP-LEVEL command that was running. Inside a
/// procedure that is the CALL, and the line a call op carries there is the
/// body's own — a three-line procedure called from line 10 reported `line 3`,
/// where tclsh reports `(procedure "p" line 3)` for that position and
/// `(file … line 10)` for the file. Printing the body's line under a `(file …)`
/// label is worse than printing none, and printing none is what every other
/// run-time failure inside a procedure already does here.
///
/// Frame 0 is the chunk's own top level (see `crate::cmd_scope`), so anything
/// above it is a procedure body.
fn located(vm: &VM, line: usize) -> Option<usize> {
    (vm.frames.len() <= 1).then_some(line)
}

/// The half of [`invoke`] after the lookup, so that a caller which has already
/// looked the name up — [`expand_call_op`], which needs to know whether it missed
/// before it decides what else the name could be — does not look it up twice. `ns`
/// is the namespace the call was written in, when that is not the global one.
fn dispatch(
    interp: &Shared,
    vm: &mut VM,
    name: &str,
    args: &[Value],
    line: usize,
    defined: Option<RuntimeProc>,
    ns: Option<&str>,
) -> Result<(), TclError> {
    let at = located(vm, line);
    let here = move |msg: String| TclError {
        msg,
        line: at,
        code: crate::runtime::TCL_ERROR,
        level: 0,
        errorcode: None,
        info: None,
        opts: Vec::new(),
    };
    match defined {
        // A procedure the script defined shadows a foreign command of the same
        // name, which is the order tclsh resolves in.
        Some(p) if chunk_key(&p.chunk) == chunk_key(&vm.chunk) => {
            enter(vm, name, &p, args).map_err(here)
        }
        // The same procedure, reached from a chunk its body is not in.
        // Only the location is filled in: the error keeps its code, level and
        // `-errorcode`, which rebuilding it from the message dropped.
        Some(p) => enter_elsewhere(interp, vm, name, &p, args).map_err(|e| match e.line {
            Some(_) => e,
            None => TclError { line: at, ..e },
        }),
        // A registered Tk command is the only thing a chunk hands control to
        // that can read or write the interpreter's variables behind its back,
        // so this is where the running slot vector and the interpreter's map
        // are brought into agreement and the traces that costs are fired. The
        // sync sits on *this* arm rather than around the whole op because the
        // arm above it is an ordinary procedure call, which cannot do that and
        // should not pay for it. See `crate::runtime::sync_out`; when nothing
        // is traced each side is one atomic load.
        None => {
            if let Some(outcome) = object_command(interp, vm, name, None, args) {
                vm.push(outcome?);
                return Ok(());
            }
            let value = match foreign(interp, vm, name, args) {
                Ok(()) => return Ok(()),
                Err(e) => unknown(interp, vm, ns, name, args, TclError { line: at, ..e })?,
            };
            vm.push(value);
            Ok(())
        }
    }
}

/// Enter a procedure's body, having arranged the actual arguments the way its
/// prologue expects them.
///
/// This is [`Compiler::push_actuals`] at run time and it makes the same three
/// decisions: refuse an argument count the signature does not admit, supply a
/// default for each omitted parameter, and fold the surplus into `args`. The
/// frame is the one `Op::Call` would have pushed — `stack_base` beneath the
/// formals, so `Op::ReturnValue` truncates back past them — and `vm.ip` is
/// already the op after this one, which is where the body returns to.
fn enter(vm: &mut VM, name: &str, p: &RuntimeProc, args: &[Value]) -> Result<(), String> {
    let actuals = actuals(name, &p.sig, args)?;
    let base = vm.stack.len();
    for value in actuals {
        vm.push(value);
    }
    vm.frames.push(Frame {
        return_ip: vm.ip,
        stack_base: base,
        slots: Vec::new(),
        // fusevm 0.17.0: a frame carries the entry point of the subroutine it is
        // running, and `Op::Call` fills it in. This call is dispatched by
        // [`ext::DYN_CALL`] instead — a procedure whose name only a run-time
        // table resolves — so it fills it in itself. Leaving it `None` would make
        // the activation invisible to `VM::slot_names_at` and to
        // `crate::runtime::levels`, so `info level`, `uplevel` and `upvar` would
        // all count one level too few inside such a procedure.
        entry_ip: Some(p.entry),
    });
    vm.ip = p.entry;
    Ok(())
}

/// One value per formal parameter, which is what a procedure's fixed prologue
/// expects: refuse an argument count the signature does not admit, supply a
/// default for each omitted parameter, and fold the surplus into `args`.
///
/// [`Compiler::push_actuals`] makes the same three decisions while compiling, for
/// a call whose callee the compiler knows. This is that function for a callee only
/// the run-time table knows, and it is one function rather than one per entry path
/// so that a jump into the body and a run of the body in another chunk cannot
/// disagree about what the arguments are.
pub(crate) fn actuals(name: &str, sig: &Signature, args: &[Value]) -> Result<Vec<Value>, String> {
    let fixed = sig.fixed();
    if args.len() < sig.required || (!sig.variadic && args.len() > fixed) {
        return Err(format!("wrong # args: should be \"{}\"", sig.usage(name)));
    }
    let mut out = Vec::with_capacity(sig.params.len());
    for (i, param) in sig.params[..fixed].iter().enumerate() {
        out.push(match args.get(i) {
            Some(v) => v.clone(),
            // `required` guarantees the omitted parameters have defaults.
            None => literal_value(param.default.as_deref().expect("defaulted parameter")),
        });
    }
    if sig.variadic {
        let rest: Vec<String> = args[fixed.min(args.len())..]
            .iter()
            .map(to_tcl_string)
            .collect();
        out.push(Value::Str(Arc::new(list::join(&rest))));
    }
    Ok(out)
}

/// Call a procedure whose body was compiled into another chunk.
///
/// An entry point is an op index, so this cannot be a jump: the body runs on a
/// VM of its own over the chunk it belongs to
/// ([`crate::runtime::call_in_chunk`]), and the value it returns is pushed here
/// as the call's result. The variables are the interpreter's either way — the
/// chunk being left writes its slot vector back before the nested run and re-reads
/// it after, which is the exchange `eval` already makes — so the two runs are one
/// interpreter and one set of globals.
///
/// This is what makes a procedure callable from anywhere in an interpreter rather
/// than only from the chunk that defined it: `source`, `eval`, an `after` script
/// and a Tk binding script are each a chunk of their own, and in tclsh a
/// procedure is visible from all of them.
fn enter_elsewhere(
    interp: &Shared,
    vm: &mut VM,
    name: &str,
    p: &RuntimeProc,
    args: &[Value],
) -> Result<(), TclError> {
    let actuals = actuals(name, &p.sig, args).map_err(TclError::plain)?;
    let chunk = Arc::clone(&p.chunk);
    let (entry, projected) = (p.entry, p.projected);
    let mut words = vec![Value::Str(Arc::new(name.to_string()))];
    words.extend_from_slice(args);
    let value = crate::runtime::with_written_back(interp, vm, |interp| {
        crate::levels::called_as(words);
        crate::runtime::call_in_chunk(
            interp,
            &chunk,
            entry,
            projected,
            crate::levels::caller_level(),
            actuals,
        )
    })?;
    vm.push(value);
    Ok(())
}

/// A name no procedure answers to: a command Tk registered, or nothing.
///
/// Without the `tk` feature there is no second table to consult, and the answer
/// is the `invalid command name` the compiler used to defer — same wording,
/// same line.
fn foreign(interp: &Shared, vm: &mut VM, name: &str, args: &[Value]) -> Result<(), TclError> {
    // A bare operator `namespace import ::tcl::mathop::*` brought in, reached
    // by a computed name: `set op +; $op 1 2`. The registry maps it to the
    // builtin, which is run on the arguments as they are; a `wrong # args`
    // names the operator as the script wrote it, as `Tcl_WrongNumArgs` does.
    if let Some(origin) = crate::cmd_namespace::imported_builtin(interp, name) {
        let value = crate::cmd_mathop::call(vm, name, &origin, args).map_err(TclError::plain)?;
        vm.push(value);
        return Ok(());
    }
    // An ensemble command decides its callee only now, from its subcommand.
    if let Some(target) = ensemble_target(interp, vm, name, args)? {
        let EnsembleTarget {
            words,
            replaced,
            called,
        } = target;
        let prefix = words[..replaced].to_vec();
        let words: Vec<Value> = words.into_iter().map(|w| Value::Str(Arc::new(w))).collect();
        let callee = to_tcl_string(&words[0]);
        let defined = defined_proc(interp, &callee);
        let outcome = if defined.is_none() && reaches_builtin(interp, None, &callee) {
            // Its variables are those of the frame the ensemble was called in.
            let declared = crate::cmd_scope::running_declared(vm);
            as_script(interp, vm, &words, Some(&declared))
        } else {
            dispatch(interp, vm, &callee, &words[1..], 0, defined, None)
        };
        let called = format!("{name} {called}");
        return outcome.map_err(|e| e.usage_of(&prefix, &called));
    }
    #[cfg(feature = "tk")]
    {
        // Two exchanges, and they are not the same one.
        //
        // `sync_out` fires the write traces a Tk widget's `-variable` may have
        // on it, and `sync_in` re-empties the read-traced slots so the next
        // read fires. Both are one atomic load when nothing is traced.
        //
        // `flush_globals`/`reseed_globals` move *every* variable, because the
        // command being called may re-enter the interpreter — a `-command`
        // callback, a `bind` script and an `after` script are all evaluated
        // from inside Tk while this call is on the stack. Without them a
        // callback cannot see a variable the script set, and what the callback
        // sets never reaches the script.
        crate::runtime::sync_out(interp, vm).map_err(TclError::plain)?;
        crate::runtime::flush_globals(vm, interp);
        let outcome = crate::tk::dispatch::invoke(name, args);
        // Even a command that failed may have written a variable before it
        // failed, exactly as a failing script's `set` still counts, so taking
        // the interpreter's values back up is not on the success path only.
        crate::runtime::reseed_globals(vm, interp);
        crate::runtime::sync_in(interp, vm);
        vm.push(Value::Str(std::sync::Arc::new(
            outcome.map_err(TclError::plain)?,
        )));
        Ok(())
    }
    #[cfg(not(feature = "tk"))]
    {
        let _ = (interp, vm, args);
        Err(TclError::plain(format!("invalid command name \"{name}\"")))
    }
}

/// [`ext::EXPAND_CALL`]: the operands are the script line, the enclosing body's
/// declarations, and then one flag and one value per word of the command, in the
/// order the compiler pushed them.
///
/// The words become an argument vector — a flagged one contributing its list
/// elements, an unflagged one contributing itself — and the vector's first
/// element is the command's name. Which command that is decides how it runs:
///
/// * a procedure, from the run-time table, entered exactly as [`call_op`] enters
///   one;
/// * one of this frontend's own commands, which is compiled — the arguments are
///   values by now, so the command is rebuilt as a *list* and evaluated, and a
///   list evaluated as a script is one command whose words are its elements with
///   no further substitution. That is what `eval [list …]` means in Tcl, and it
///   is why `set {*}{a b}` assigns rather than being refused for an argument
///   count no compiler could have known;
/// * anything else — a command Tk registered, or nothing at all — through
///   [`foreign`], which answers `invalid command name` when it is nothing.
///
/// A command whose words all expand to nothing is not an error: `{*}{}` alone
/// runs no command and answers the empty string in tclsh 9.0.4 (measured, and
/// `catch {{*}{}}` there is 0). That is `INST_INVOKE_EXPANDED`'s own arm —
/// "Nothing was expanded, return {}", `generic/tclExecute.c:2740-2750`.
///
/// The splice refuses a word that is not a well-formed list, as
/// `INST_EXPAND_STKTOP` does with `TclListObjGetElements`
/// (`generic/tclExecute.c:2645-2656`: "Make sure that the element at stackTop is
/// a list; if not, just leave with an error"), which is where `unmatched open
/// quote in list` comes from.
pub(crate) fn expand_call_op(interp: &Shared, vm: &mut VM, argc: u8) -> Result<(), TclError> {
    let mut values = Vec::with_capacity(argc as usize);
    for _ in 0..argc {
        values.push(vm.pop());
    }
    values.reverse();
    let line = match values.first() {
        Some(Value::Int(n)) => *n as usize,
        _ => 0,
    };
    // The body's `global`/`variable` declarations, which a builtin reached
    // here needs in order to run against the procedure's frame.
    let declared = to_tcl_string(&values[1]);
    let (ns, declared) = match declared.split_once(crate::oo::NS_MARK) {
        Some((ns, rest)) => (Some(crate::oo::current_ns(interp, ns)), rest.to_string()),
        None => (None, declared),
    };
    let at = located(vm, line);
    let here = move |msg: String| TclError {
        msg,
        line: at,
        code: crate::runtime::TCL_ERROR,
        level: 0,
        errorcode: None,
        info: None,
        opts: Vec::new(),
    };
    let words = splice(&values[2..]).map_err(here)?;
    let Some(first) = words.first() else {
        vm.push(Value::Str(Arc::new(String::new())));
        return Ok(());
    };
    let name = to_tcl_string(first);
    // The name resolves in the namespace the command was written in first.
    let scoped = ns
        .as_deref()
        .filter(|_| !name.starts_with("::"))
        .map(|ns| crate::cmd_namespace::resolve(ns, &name))
        .filter(|scoped| defined_proc(interp, scoped).is_some());
    // Then in the namespaces on that one's path.
    let found = match scoped {
        None => through_path(interp, ns.as_deref(), &name),
        Some(_) => None,
    };
    let (mut words, mut name) = (words, name);
    if let Some(fqn) = found
        .as_deref()
        .filter(|fqn| defined_proc(interp, fqn).is_none())
    {
        name = fqn.to_string();
        words[0] = Value::Str(Arc::new(name.clone()));
    }
    let args = &words[1..];
    let scoped = scoped.or(found).unwrap_or_else(|| name.clone());
    // An execution trace on the command makes the call synchronous: the callee
    // runs to its end here, and `leave` is told what it did.
    let enters = crate::cmd_trace::execution_scripts(interp, &scoped, "enter");
    let leaves = crate::cmd_trace::execution_scripts(interp, &scoped, "leave");
    if !enters.is_empty() || !leaves.is_empty() {
        let line_text = list::join(&words.iter().map(to_tcl_string).collect::<Vec<_>>());
        crate::cmd_trace::run_scripts(interp, vm, &enters, &[line_text.clone(), "enter".into()])
            .map_err(|e| here(e.msg))?;
        let defined = defined_proc(interp, &scoped);
        let outcome = match &defined {
            Some(p) => enter_elsewhere(interp, vm, &name, p, args),
            None if reaches_builtin(interp, ns.as_deref(), &name) => {
                as_script(interp, vm, &words, Some(&declared))
                    .map_err(|e| TclError { line: at, ..e })
            }
            None => dispatch(interp, vm, &name, args, line, None, ns.as_deref()),
        };
        let (code, result) = match &outcome {
            Ok(()) => (
                "0".to_string(),
                vm.stack.last().map(to_tcl_string).unwrap_or_default(),
            ),
            Err(e) => (e.code.to_string(), e.msg.clone()),
        };
        crate::cmd_trace::run_scripts(
            interp,
            vm,
            &leaves,
            &[line_text, code, result, "leave".into()],
        )
        .map_err(|e| here(e.msg))?;
        return outcome;
    }
    // A procedure of this interpreter wins over the compiled command of the same
    // name: it replaced that command when its `proc` ran.
    let defined = defined_proc(interp, &scoped);
    if defined.is_none() && reaches_builtin(interp, ns.as_deref(), &name) {
        return as_script(interp, vm, &words, Some(&declared)).map_err(|e| TclError {
            // A `return`, `break` or `continue` the command ran keeps its code and
            // the levels it has left to cross; only the place is this call's.
            line: at,
            ..e
        });
    }
    if defined.is_none() {
        if let Some(outcome) = object_command(interp, vm, &name, ns.as_deref(), args) {
            vm.push(outcome?);
            return Ok(());
        }
    }
    dispatch(interp, vm, &name, args, line, defined, ns.as_deref())
}

/// Splice the `(flag, value)` pairs [`ext::EXPAND_CALL`] carries into one
/// argument vector.
///
/// A flagged word's value is parsed as a Tcl list and its elements are spliced in
/// place of it, which is rule 5's definition of `{*}`; an unflagged one is passed
/// through as the value it is, so a number the VM computed stays a number.
fn splice(pairs: &[Value]) -> Result<Vec<Value>, String> {
    let mut out = Vec::with_capacity(pairs.len() / 2);
    for pair in pairs.chunks(2) {
        let [flag, value] = pair else {
            // The compiler emits the pairs; an odd count is a corrupt chunk.
            return Err("malformed expanded call".to_string());
        };
        if matches!(flag, Value::Int(0)) {
            out.push(value.clone());
            continue;
        }
        for element in list::split(&to_tcl_string(value))? {
            out.push(Value::Str(Arc::new(element)));
        }
    }
    Ok(out)
}

/// Run the command `words` spells by evaluating it: the words as a *list*, which
/// as a script is one command with those words and no substitution left to do.
///
/// The one path a compiled command can be reached by when its argument count was
/// not known while the script was read. It costs a compilation of the rebuilt
/// command — [`crate::cache`] keeps it, so a call repeated with the same values
/// compiles once — which is the price of not having a second implementation of
/// every command that takes an argument vector.
///
/// Inside a procedure the command runs against that procedure's frame, as
/// `eval` does there ([`crate::runtime::in_frame`]): `set z incr; $z foo` and
/// `set {*}{a b}` reach the local, not a global of the same name. `declared` is
/// the body's `global`/`variable` declarations, the one fact about the frame
/// the frame does not hold; `None` from a call site that has no body to speak
/// for — an ensemble's mapping, resolved in [`foreign`] — which keeps the
/// interpreter's table.
fn as_script(
    interp: &Shared,
    vm: &mut VM,
    words: &[Value],
    declared: Option<&str>,
) -> Result<(), TclError> {
    run_words(interp, vm, words, declared, true)
}

/// [`as_script`], where `rebuilt` says the words are those of the command the
/// running chunk is at, which that chunk logs as it was written.
fn run_words(
    interp: &Shared,
    vm: &mut VM,
    words: &[Value],
    declared: Option<&str>,
    rebuilt: bool,
) -> Result<(), TclError> {
    let text: Vec<String> = words.iter().map(to_tcl_string).collect();
    let src = list::join(&text);
    // The innermost procedure activation, as `eval` inside a body finds it.
    let up = crate::runtime::levels(vm).first().copied();
    let run = |interp: &Shared| {
        crate::runtime::run_source(interp, &src).map_err(|mut e| {
            if let Some(info) = e.info.as_deref_mut().filter(|_| rebuilt) {
                info.entries.pop_if(|entry| entry.text == src);
            }
            e
        })
    };
    if let (Some(declared), Some(up)) = (declared, up) {
        let value = crate::runtime::in_frame(interp, vm, up, declared, run)?;
        vm.push(value);
        return Ok(());
    }
    let value = crate::runtime::with_written_back(interp, vm, run)?;
    vm.push(value);
    Ok(())
}

/// The entry in the compiler's set of run-time names that says a name has more
/// than one top-level definition, and so no body a chunk's address book could
/// give for it.
fn defined_twice(name: &str) -> String {
    format!("\u{0}twice:{name}")
}

impl Compiler {
    /// `proc name args body`.
    pub(crate) fn cmd_proc(&mut self, args: &[Word]) -> Result<(), CompileError> {
        let [name_w, spec_w, body_w] = args else {
            return self.error("wrong # args: should be \"proc name args body\"");
        };
        // A `proc` the script's own text runs exactly once binds its name while
        // this compiler is running, so its calls can be `Op::Call`. Anywhere
        // else the binding is an event at run time, and both halves of that —
        // the definition and every call — go through the run-time table.
        let name = self.literal_of(name_w, "procedure name")?.to_string();
        // The same goes for a name the script binds more than once, which only
        // the running script can say the holder of.
        let at_top = self.top_level && !self.runtime.contains(&defined_twice(&name));
        // A procedure in place of a built-in command: every call to the name is
        // decided when it runs, the built-in answering until the `proc` has.
        if crate::names::is_command(&name) {
            self.note_traced_command(&name);
            self.seen_runtime.insert(name.clone());
        }
        let spec = self.literal_of(spec_w, "argument list")?.to_string();
        // Asked for before anything is recorded, so a computed body hands the
        // whole definition to run time with no name claimed for this chunk.
        self.literal_bodies([body_w])?;
        let mut sig = match parse_signature(&spec) {
            Ok(sig) => sig,
            Err(msg) => return self.error(msg),
        };
        // The body's source text, which `info body` answers with. [`prescan`]
        // recorded it already for a definition among the script's own commands,
        // and this record replaces that one — so it has to carry the text too,
        // or `info body` on a procedure defined at the top level would find a
        // signature with no body.
        sig.body = body_w.as_literal().map(str::to_string);
        if !at_top {
            // Recorded for the next pass, which is what turns every call to
            // this name — including the ones already compiled above it — into a
            // run-time lookup. A definition in a branch that is never taken is
            // recorded too: the name being *conditional* is the fact that
            // matters, not whether the condition holds.
            self.seen_runtime.insert(name.clone());
        } else if !self.defined.insert(name.clone()) {
            // The second definition of the name: the next pass binds it, and the
            // first, when they run.
            self.seen_runtime.insert(name.clone());
            self.seen_runtime.insert(defined_twice(&name));
        }
        let slots = u8::try_from(sig.params.len())
            .map_err(|_| {
                self.err(format!(
                    "procedure \"{name}\" has more than 255 formal parameters"
                ))
            })?
            .into();
        if at_top {
            // The signature a call site needs in order to arrange the actuals
            // itself. A conditional definition supplies it at run time instead,
            // out of the argument-list text [`ext::PROC_DEFINE`] carries.
            self.procs.insert(name.clone(), sig.clone());
        }
        // A body that will not parse is still a definition: tclsh compiles a
        // procedure's body when it is first called, so `proc p {} {puts "x}`
        // with `p` never called runs to completion there. The failure becomes
        // the body's only instruction, which is where calling it finds it.
        let body = self.body_of(body_w)?;

        let skip = self.emit(Op::Jump(usize::MAX), 0);
        let entry = self.b.current_pos();

        // The body compiles in its own frame: a fresh slot scope, no enclosing
        // loop to break out of, and no enclosing `catch`.
        let outer_depth = std::mem::replace(&mut self.depth, slots);
        let outer_loops = std::mem::take(&mut self.loops);
        let outer_catch = std::mem::replace(&mut self.catch_depth, 0);
        let outer_scope = self.scope.replace(scope_for(&sig));
        let outer_top = std::mem::replace(&mut self.top_level, false);

        for slot in (0..slots).rev() {
            self.emit(Op::SetSlot(slot as u16), -1);
        }
        let barrier = self.emap.enter_body(false);
        let compiled = match &body {
            crate::compiler::Body::Script(script) => self.script_value(script),
            crate::compiler::Body::Deferred { prefix, msg } => {
                let ran = match prefix {
                    Some(prefix) => self.script_value(prefix).map(|()| {
                        self.emit(Op::Pop, -1);
                    }),
                    None => Ok(()),
                };
                let msg = msg.clone();
                ran.and_then(|()| self.raise_at_run_time(&msg))
            }
        };
        self.emap.leave_body(barrier);
        // A body that falls off its end returns the value of its last command.
        self.emit(Op::ReturnValue, -1);

        self.depth = outer_depth;
        self.loops = outer_loops;
        self.catch_depth = outer_catch;
        // The body's scope is taken rather than dropped: its slot names are what
        // lets a nested script reach this procedure's variables at run time —
        // `eval` in a body, `uplevel`, `upvar` — and they are only known once the
        // whole body has been lowered, since a local is allocated a slot the
        // first time the body mentions it.
        //
        // The names are recorded twice, into two tables that are read by
        // different questions. `ChunkBuilder::set_sub_slot_names` (fusevm 0.17.0)
        // puts them in the chunk, keyed by the body's entry point, which is what
        // `VM::slot_names_at` answers from — a frame the VM entered through
        // `Op::Call`. [`Compiler::publish_slot_names`] puts them in a table keyed
        // by the body's *op range*, which is what attributes a frame to a body
        // when the question starts from the instruction pointer instead: `upvar`
        // has an absolute Tcl level and no `Op::Call` of its own to read an entry
        // point from. See [`crate::cmd_scope`].
        // What its names are bound to is asked while it is still the scope the
        // names resolve in: `global x` in a namespace's procedure is `::x`.
        let declared = self.scope.as_ref().map(|scope| self.bound_names(scope));
        let body_scope = std::mem::replace(&mut self.scope, outer_scope);
        self.top_level = outer_top;
        compiled?;

        let after = self.b.current_pos();
        self.b.patch_jump(skip, after);
        if let Some(scope) = body_scope {
            self.b.set_sub_slot_names(entry, slot_names_of(&scope));
            self.publish_slot_names(&scope, declared.unwrap_or_default(), entry, after);
            self.note_namespace(entry, after);
        }
        if at_top {
            // The address book `Op::Call` and `coroutine` resolve through. Only
            // a top-level definition earns one: two conditional definitions may
            // share a name, and `Chunk::find_sub` answers with the first entry
            // registered under it, which would send both calls to one body.
            let name_idx = self.b.add_name(&name);
            self.b.add_sub_entry(name_idx, entry);
        }
        // Every definition binds its name in the run-time table as well, because
        // the chunk's own address book answers only inside the chunk: a `source`d
        // file, an `eval`, an `after` script and a Tk binding script are each a
        // chunk of their own, and in tclsh a procedure defined at one script's top
        // level is callable from all of them. Five ops per definition, run once —
        // a call the compiler *can* resolve is still `Op::Call`, so nothing on a
        // call path pays for this.
        // The body text rides along for `info body`, which asks the run-time
        // table as `TclFindProc` does.
        self.push_str(&name);
        self.push_str(&spec);
        self.push_str(sig.body.as_deref().unwrap_or_default());
        self.push_value(Value::Int(entry as i64));
        // Four operands off the stack for `proc`'s own empty result on.
        self.emit(Op::Extended(ext::PROC_DEFINE, 4), -3);
        Ok(())
    }

    /// A call to a command whose name is resolved when the call runs: a
    /// procedure some conditional `proc` defines, or a command Tk registered.
    ///
    /// The line, the name, then the arguments, then the op that pops all of
    /// them. The arguments are lowered exactly as any other command's are, so a
    /// command substitution inside one still runs before the dispatch — and
    /// still runs even when the dispatch then fails, which is the order Tcl
    /// substitutes in and the order [`Compiler::defer`] already preserved.
    pub(crate) fn call_runtime(&mut self, name: &str, args: &[Word]) -> Result<(), CompileError> {
        self.call_runtime_named(name, args.len(), |c| {
            args.iter().try_for_each(|arg| c.word(arg))
        })
    }

    /// [`Compiler::call_runtime_scoped`] for a call whose `argc` arguments are not
    /// words: `push` lowers them, one value each.
    pub(crate) fn call_runtime_with(
        &mut self,
        name: &str,
        argc: usize,
        push: impl FnOnce(&mut Self) -> Result<(), CompileError>,
    ) -> Result<(), CompileError> {
        if self.ns.at_global() {
            return self.call_runtime_named(name, argc, push);
        }
        let scoped = format!("{}{}{name}", self.ns.current, crate::oo::NS_MARK);
        self.call_runtime_named(&scoped, argc, push)
    }

    fn call_runtime_named(
        &mut self,
        name: &str,
        argc: usize,
        push: impl FnOnce(&mut Self) -> Result<(), CompileError>,
    ) -> Result<(), CompileError> {
        let count = u8::try_from(argc + 2)
            .map_err(|_| self.err(format!("more than 253 arguments to the command \"{name}\"")))?;
        self.push_value(Value::Int(self.command_line as i64));
        self.push_str(name);
        push(self)?;
        // The op consumes the line, the name and every argument, and leaves the
        // command's value: `count` off the stack for one on. The two operands
        // the compiler synthesised are part of that count, so the depth this
        // reports is one deeper than a call with the name alone would be.
        self.emit(Op::Extended(ext::DYN_CALL, count), 1 - count as i32);
        Ok(())
    }

    /// [`Compiler::call_runtime`] for a name no module claims, written inside
    /// a namespace: the namespace travels in front of the name, so that the
    /// run-time lookup can try the namespace's command before the global one
    /// and an object created by the call is named from there.
    pub(crate) fn call_runtime_scoped(
        &mut self,
        name: &str,
        args: &[Word],
    ) -> Result<(), CompileError> {
        if name.starts_with("::") {
            return self.call_runtime(name, args);
        }
        self.call_runtime_with(name, args.len(), |c| {
            args.iter().try_for_each(|arg| c.word(arg))
        })
    }

    /// A command with at least one `{*}` word (rule 5 of the dodekalogue).
    ///
    /// The whole command is handed to run time: the line, then every word as a
    /// flag and a value, then [`ext::EXPAND_CALL`], which splices the flagged
    /// ones and calls whatever the result spells. Nothing is resolved here
    /// because nothing can be — `{*}$list` decides the argument count when the
    /// list is read, and `{*}$cmd` decides the command's *name* the same way.
    ///
    /// The words are lowered in the order they were written, so a command
    /// substitution in one still runs before the dispatch and still runs when
    /// the dispatch then fails: `n [puts before] {*}{x "y}` prints `before` and
    /// then reports `unmatched open quote in list` in tclsh 9.0.4 (measured).
    pub(crate) fn call_expanded(&mut self, words: &[Word]) -> Result<(), CompileError> {
        let count = u8::try_from(2 + 2 * words.len()).map_err(|_| {
            self.err("more than 126 words in a command with {*} argument expansion".to_string())
        })?;
        self.push_value(Value::Int(self.command_line as i64));
        // The body's declarations, for a builtin this call turns out to reach:
        // it runs against the procedure's frame. Empty at a script's top level.
        let declared = self.declared_globals().unwrap_or_default();
        // And the namespace the command was written in, in front, when it is
        // not the global one: the name it computes resolves there first.
        let declared = if self.ns.at_global() {
            declared
        } else {
            format!("{}{}{declared}", self.ns.current, crate::oo::NS_MARK)
        };
        self.push_str(&declared);
        for w in words {
            self.emit(Op::LoadInt(i64::from(w.expand)), 1);
            self.word_value(w)?;
        }
        self.emit(Op::Extended(ext::EXPAND_CALL, count), 1 - count as i32);
        Ok(())
    }

    /// A call to a procedure this script defines.
    pub(crate) fn call_proc(&mut self, name: &str, args: &[Word]) -> Result<(), CompileError> {
        let slots = self.push_actuals(name, args)?;
        let name_idx = self.b.add_name(name);
        self.emit(Op::Call(name_idx, slots as u8), 1 - slots as i32);
        Ok(())
    }

    /// Push exactly one value per formal parameter of the procedure `name`,
    /// which is what its fixed prologue expects, and answer how many. This is
    /// where a call adapts to the signature: an omitted parameter's default is
    /// pushed here, and surplus arguments are collected into `args` here.
    ///
    /// `coroutine` uses it too — the body of a coroutine is entered with the
    /// same convention as a call, only from a fresh VM the driver positions.
    pub(crate) fn push_actuals(
        &mut self,
        name: &str,
        args: &[Word],
    ) -> Result<usize, CompileError> {
        let sig = self.procs.get(name).cloned().expect("known procedure");
        let fixed = sig.fixed();
        if args.len() < sig.required || (!sig.variadic && args.len() > fixed) {
            return self.error(format!("wrong # args: should be \"{}\"", sig.usage(name)));
        }

        for (i, param) in sig.params[..fixed].iter().enumerate() {
            match args.get(i) {
                Some(w) => self.word(w)?,
                // `required` guarantees the omitted parameters have defaults.
                None => self.push_text(param.default.as_deref().expect("defaulted parameter")),
            }
        }
        if sig.variadic {
            let extra = &args[fixed.min(args.len())..];
            let count = u8::try_from(extra.len()).map_err(|_| {
                self.err(format!(
                    "more than 255 arguments collected into \"args\" of \"{name}\""
                ))
            })?;
            for w in extra {
                self.word(w)?;
            }
            self.emit(Op::Extended(ext::LIST, count), 1 - extra.len() as i32);
        }
        Ok(sig.params.len())
    }

    /// `return ?-code code? ?result?`.
    pub(crate) fn cmd_return(&mut self, args: &[Word]) -> Result<(), CompileError> {
        // `-code` and `-level` may be written in either order and any number of
        // times, the last of each winning, which is how `Tcl_ReturnObjCmd`
        // reads them.
        // `Tcl_ReturnObjCmd` (`generic/tclCmdMZ.c`) reads every word but an
        // odd last one as an option pair, whatever the word is: `return a b c`
        // states option `a` and returns `c`.
        let (mut rest, result) = match args.len() % 2 {
            1 => (&args[..args.len() - 1], args.last()),
            _ => (args, None),
        };
        let mut code = crate::runtime::TCL_OK;
        let mut level = 1;
        // `-errorcode`, kept as the WORD so a computed one
        // (`return -errorcode $c`) is evaluated where it is written.
        let mut errorcode: Option<&Word> = None;
        // Whether `-options` was written: the dictionary a `catch` handed
        // back, a value merged when the command runs.
        let mut has_options = false;
        // Every option as written, in order — `-options` merges with the
        // others by position, the later of any two winning.
        let mut pairs: Vec<(&Word, &Word)> = Vec::new();
        while let [first, value, tail @ ..] = rest {
            match first.as_literal() {
                Some("-code") => {
                    let text = self.literal_of(value, "return code")?.to_string();
                    code = match text.as_str() {
                        "ok" => crate::runtime::TCL_OK,
                        "error" => crate::runtime::TCL_ERROR,
                        "return" => crate::runtime::TCL_RETURN,
                        "break" => crate::runtime::TCL_BREAK,
                        "continue" => crate::runtime::TCL_CONTINUE,
                        n => match crate::runtime::c_int(n) {
                            Some(n) => n,
                            // Raised when the command runs, where tclsh
                            // raises it: `catch {return -code bogus}` is 1.
                            None => {
                                return Err(self.deferrable_err(format!(
                                    "bad completion code \"{n}\": must be ok, error, return, \
                                     break, continue, or an integer"
                                )))
                            }
                        },
                    };
                }
                Some("-level") => {
                    let text = self.literal_of(value, "return level")?.to_string();
                    level = match crate::runtime::c_int(&text) {
                        Some(n) if n >= 0 => n,
                        _ => {
                            return Err(self.deferrable_err(format!(
                                "bad -level value: expected non-negative integer \
                                 but got \"{text}\""
                            )))
                        }
                    };
                }
                Some("-errorcode") => errorcode = Some(value),
                // The record an error carries is merged when the command runs, as
                // `-options` is.
                Some("-errorinfo" | "-errorstack" | "-errorline") => has_options = true,
                // `-options`, and any option `return` gives no meaning to, is
                // merged when the command runs and kept in the exception's
                // dictionary (`TclMergeReturnOptions`).
                _ => has_options = true,
            }
            pairs.push((first, value));
            rest = tail;
        }
        // `TclMergeReturnOptions` (`generic/tclResult.c`): `return -code return
        // -level N` is `return -code ok -level N+1`, so `return -code return
        // -level 0 x` is a plain `return x` and `return -code return x` returns
        // from the caller too, each with code `ok` in its options.
        if code == crate::runtime::TCL_RETURN {
            level += 1;
            code = crate::runtime::TCL_OK;
        }
        if has_options {
            return self.return_with_options(&pairs, result);
        }

        // `TclProcessReturn` with `-level 0` hands back the code itself, and
        // code `ok` is no exception at all: `return -level 0 x` is a command
        // whose value is `x`, so an `lmap` body ending in it collects `x` and
        // the loop carries on. A `-errorcode` word is still evaluated where it
        // is written.
        if level == 0 && code == crate::runtime::TCL_OK {
            if let Some(w) = errorcode {
                self.word(w)?;
                self.emit(Op::Pop, -1);
            }
            match result {
                Some(w) => self.word(w)?,
                None => self.push_empty(),
            }
            return Ok(());
        }

        // The one case that is a plain frame return rather than a raised code:
        // an ordinary `return` from a procedure body, with no `catch` between
        // it and the frame it is returning from. Inside a `catch` even a bare
        // `return` is code 2 to that `catch`, which is what lets a script tell
        // "the body returned" from "the body finished".
        let plain = level == 1
            && code == crate::runtime::TCL_OK
            && self.catch_depth == 0
            && errorcode.is_none();
        if plain && self.scope.is_some() {
            match result {
                Some(w) => self.word(w)?,
                None => self.push_empty(),
            }
            // Every loop this return leaves has a region open at run time, and
            // its `LOOP_LEAVE` is never reached: closed here, or the record
            // outlives the frame and the next `CATCH_END` pops it in place of
            // its own. Measured: `proc p {} {while 1 {return 1}}; catch p;
            // error E` re-entered the `catch` handler with `E`.
            for _ in 0..self.loops.len() {
                self.emit(Op::Extended(ext::LOOP_LEAVE, 0), 0);
            }
            self.emit(Op::ReturnValue, -1);
            self.push_empty();
            return Ok(());
        }
        // Anything else is raised and spends its levels on the way out —
        // including a plain `return` outside any procedure, which spends its one
        // level against the script it is written in. That is what ends the
        // outermost script with its result ([`crate::runtime::Interp::eval`]),
        // what `source` absorbs, and what carries `eval {return x}` out of the
        // `eval` to the procedure or script around it, as tclsh does.
        // `Op::ReturnValue` here, with no call frame to return from, did not
        // end the run cleanly: measured, `puts e1; return x` wrote `e1` twice.
        // Pushed under the message so the handler, which pops level/code/message
        // in that order, finds it last. The inline operand says it is there —
        // `RAISE` is emitted from two places and only this one can state a code.
        if let Some(w) = errorcode {
            self.word(w)?;
        }
        match result {
            Some(w) => self.word(w)?,
            None => self.push_empty(),
        }
        self.emit(Op::LoadInt(i64::from(code)), 1);
        self.emit(Op::LoadInt(i64::from(level)), 1);
        if errorcode.is_some() {
            self.emit(Op::Extended(ext::RAISE, 1), -4);
        } else {
            self.emit(Op::Extended(ext::RAISE, 0), -3);
        }
        // Control has left; the value keeps the depth arithmetic honest.
        self.push_empty();
        Ok(())
    }

    /// `return -options dict ?result?`, with any `-code`, `-level` or
    /// `-errorcode` written beside it. The dictionary is a value — usually the
    /// one a `catch` filled in — so every option is handed over as written and
    /// merged when the command runs: `TclMergeReturnOptions`
    /// (`generic/tclResult.c`), which expands each `-options` in place and lets
    /// the later of any two settings win.
    fn return_with_options(
        &mut self,
        pairs: &[(&Word, &Word)],
        result: Option<&Word>,
    ) -> Result<(), CompileError> {
        for (key, value) in pairs {
            self.word(key)?;
            self.word(value)?;
        }
        let count = u8::try_from(pairs.len() * 2)
            .map_err(|_| self.err("too many options for one return"))?;
        self.emit(Op::Extended(ext::LIST, count), 1 - i32::from(count));
        match result {
            Some(w) => self.word(w)?,
            None => self.push_empty(),
        }
        // The op leaves one value: the result, when the merged options are
        // `-code ok -level 0` and the command simply completes.
        self.emit(Op::Extended(ext::RAISE, ext::RAISE_OPTIONS), -1);
        Ok(())
    }

    /// `global ?varname ...?` — no effect outside a procedure body.
    pub(crate) fn cmd_global(&mut self, args: &[Word]) -> Result<(), CompileError> {
        if self.scope.is_none() {
            self.push_empty();
            return Ok(());
        }
        for w in args {
            let spelled = self.linked_name_of(w)?;
            // A qualified name is called by its last part in the body.
            let name = tail(&spelled).to_string();
            if name != spelled {
                let fqn = resolve("::", &spelled);
                let here = (self.ns.current.clone(), name.clone());
                self.ns.links.insert(here, Link::Variable(fqn));
            }
            let Some(scope) = self.scope.as_mut() else {
                continue;
            };
            if scope.locals.contains_key(&name) {
                return self.error(format!("variable \"{name}\" already exists"));
            }
            scope.globals.insert(name);
        }
        self.push_empty();
        Ok(())
    }
}

/// The slot scope a procedure body starts with: one slot per formal parameter,
/// in declaration order, matching the prologue's `Op::SetSlot` sequence.
/// A procedure's slots, by name, indexed by slot number.
///
/// `Scope::locals` maps the other way and is sparse in neither direction, but a
/// frame answers by index, so this is the order fusevm wants. A slot with no
/// name cannot arise from `proc` — every slot is allocated for a mention — but
/// the vector is filled defensively so an index is never wrong by one.
fn slot_names_of(scope: &crate::compiler::Scope) -> Vec<String> {
    let mut names = vec![String::new(); scope.next_slot as usize];
    for (name, &slot) in &scope.locals {
        if let Some(at) = names.get_mut(slot as usize) {
            *at = name.clone();
        }
    }
    names
}

pub(crate) fn scope_for(sig: &Signature) -> Scope {
    let mut scope = Scope::default();
    // A formal named twice is two slots and the body's name finds the first:
    // `proc p {x x} {set x}` answers its first argument.
    for (i, p) in sig.params.iter().enumerate() {
        scope.locals.entry(p.name.clone()).or_insert(i as u16);
    }
    scope.next_slot = sig.params.len() as u16;
    scope
}

/// [`crate::cmd_process::ext::TAILCALL`]: `[declared, name, arg …]`, the command's
/// words as they were substituted, led by the body's `global` declarations.
///
/// The running activation is replaced by the call: its frame and everything it
/// left on the stack are dropped, the callee is entered with the activation's own
/// return address — so a tail-recursive loop runs in constant space — and a
/// builtin or a command of another chunk runs at the caller's level, which is
/// where `TclNRTailcallObjCmd` evaluates it (`tailcall set x 5` sets the
/// caller's `x`). `replace` is false inside a `catch` or `try` region of the
/// body, whose handler the dropped frame would skip: the call is then made from
/// the activation.
pub(crate) fn tailcall_op(
    interp: &Shared,
    vm: &mut VM,
    argc: u8,
    replace: bool,
) -> Result<(), TclError> {
    let mut words = Vec::with_capacity(argc as usize);
    for _ in 0..argc {
        words.push(vm.pop());
    }
    words.reverse();
    let declared = to_tcl_string(&words[0]);
    let words = &words[1..];
    let name = to_tcl_string(&words[0]);
    let args = &words[1..];
    // The command resolves from the namespace of the body that names it.
    let ns = crate::levels::site_in(vm).ns;
    let scoped = match name.starts_with("::") {
        true => None,
        false => defined_proc(interp, &crate::cmd_namespace::resolve(&ns, &name)),
    };
    let found = match scoped {
        None => through_path(interp, Some(&ns), &name),
        Some(_) => None,
    };
    let defined = scoped.or_else(|| defined_proc(interp, found.as_deref().unwrap_or(&name)));
    let mut declared = Some(declared.as_str());
    if replace && vm.frames.last().is_some_and(|f| f.entry_ip.is_some()) {
        let frame = vm.frames.pop().expect("an activation frame");
        vm.stack.truncate(frame.stack_base);
        vm.ip = frame.return_ip;
        if let Some(p) = &defined {
            if chunk_key(&p.chunk) == chunk_key(&vm.chunk) {
                return enter(vm, &name, p, args).map_err(TclError::plain);
            }
        }
        // The caller's own declarations are not known here; its variables are
        // reached through its frame, and a `global` it made is not visible to a
        // builtin tail-called from the callee.
        declared = Some("");
    }
    if defined.is_none() && reaches_builtin(interp, Some(&ns), &name) {
        return as_script(interp, vm, words, declared);
    }
    dispatch(interp, vm, &name, args, 0, defined, Some(&ns))
}
