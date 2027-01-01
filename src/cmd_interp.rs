//! `interp`, over the one interpreter a script runs in, and the library's
//! `unknown`.
//!
//! An alias is a command: `interp alias {} name {} target ?arg …?` enters `name`
//! in the command table, and calling it runs the target with the prefix's
//! arguments ahead of the call's, in the caller's frame and with the target's
//! name resolved from the global namespace (`AliasNRCmd`,
//! `generic/tclInterp.c`). The alias keeps the token it was made with when the
//! command is renamed, which is the name `interp alias` and `interp aliases` know
//! it by.
//!
//! Child interpreters are not implemented: every path but `{}` names none.

use std::collections::BTreeMap;
use std::sync::Arc;

use fusevm::{Op, Value, VM};

use crate::cmd_namespace::{resolve, store_key, which_command, Registry};
use crate::compiler::{CompileError, Compiler};
use crate::parser::Word;
use crate::runtime::{to_tcl_string, Shared, State, TclError};

/// Extension opcode ids owned by this module.
pub mod ext {
    pub use crate::compiler::ext::INTERP_BASE as BASE;
    /// `[namespace, word …]` → the result of `interp word …`.
    pub const INTERP: u16 = BASE;
    /// `[namespace, name, arg …]` → the error the library's `unknown` ends in.
    pub const UNKNOWN: u16 = BASE + 1;
}

/// The command names this module claims.
pub const COMMANDS: &[&str] = &["interp", "unknown"];

/// The subcommands, in the order `bad option` lists them.
const SUBCOMMANDS: &[&str] = &[
    "alias",
    "aliases",
    "bgerror",
    "cancel",
    "children",
    "create",
    "debug",
    "delete",
    "eval",
    "exists",
    "expose",
    "hide",
    "hidden",
    "issafe",
    "invokehidden",
    "limit",
    "marktrusted",
    "recursionlimit",
    "share",
    "target",
    "transfer",
];

/// Whether an id belongs to this module's block.
pub(crate) fn is_op(id: u16) -> bool {
    (ext::BASE..crate::compiler::ext::INTERP_END).contains(&id)
}

/// The aliases of an interpreter.
#[derive(Default)]
pub(crate) struct Aliases {
    /// By token.
    table: BTreeMap<String, Alias>,
}

#[derive(Clone)]
struct Alias {
    /// The command, fully qualified.
    command: String,
    /// The target's name and the arguments that go ahead of a call's.
    prefix: Vec<String>,
}

impl Aliases {
    fn at(&self, fqn: &str) -> Option<&Alias> {
        self.table.values().find(|alias| alias.command == fqn)
    }

    /// The command `fqn` is no longer an alias: something else took its name, or
    /// it was deleted.
    pub(crate) fn forget(&mut self, fqn: &str) {
        self.table.retain(|_, alias| alias.command != fqn);
    }

    /// Drop the aliases whose commands went with their namespace.
    pub(crate) fn keep_commands_of(&mut self, reg: &Registry) {
        self.table
            .retain(|_, alias| reg.command(&alias.command).is_some());
    }

    pub(crate) fn renamed(&mut self, old: &str, new: &str) {
        for alias in self.table.values_mut().filter(|a| a.command == old) {
            alias.command = new.to_string();
        }
    }
}

/// `TclPreventAliasLoop`: refuse an alias `fqn` whose target, followed from alias
/// to alias, comes back to it. `written` is the name the refusal repeats.
pub(crate) fn prevent_loop(state: &State, fqn: &str, written: &str) -> Result<(), TclError> {
    let mut at = fqn.to_string();
    while let Some(alias) = state.interp_aliases.at(&at) {
        match which_command(&state.ns, "::", &alias.prefix[0]) {
            None => return Ok(()),
            Some(next) if next == fqn => {
                return Err(coded(
                    format!("cannot define or rename alias \"{written}\": would create a loop"),
                    "TCL OPERATION INTERP ALIASLOOP",
                ))
            }
            Some(next) => at = next,
        }
    }
    Ok(())
}

fn coded(msg: String, code: &str) -> TclError {
    TclError {
        errorcode: Some(code.to_string()),
        ..TclError::plain(msg)
    }
}

fn lock(interp: &Shared) -> std::sync::MutexGuard<'_, State> {
    interp.lock().expect("interpreter lock")
}

// ── compiling ────────────────────────────────────────────────────────────

pub(crate) fn compile(c: &mut Compiler, name: &str, args: &[Word]) -> Result<(), CompileError> {
    // An alias in place of a built-in command: every call to the name is decided
    // when it runs, as `proc` has it.
    if let Some(alias) = alias_named(name, args).filter(|name| crate::names::is_command(name)) {
        c.note_traced_command(alias);
        c.seen_runtime.insert(alias.to_string());
    }
    let count = u8::try_from(args.len() + 1)
        .map_err(|_| c.err(format!("more than 254 arguments to \"{name}\"")))?;
    let ns = c.ns.current.clone();
    c.push_str(&ns);
    for w in args {
        c.word(w)?;
    }
    let op = if name == "interp" {
        ext::INTERP
    } else {
        ext::UNKNOWN
    };
    c.emit(Op::Extended(op, count), 1 - i32::from(count));
    Ok(())
}

/// The command the call `command args` makes an alias of, where it is written out.
pub(crate) fn alias_named<'a>(command: &str, args: &'a [Word]) -> Option<&'a str> {
    let [sub, path, name, _target_path, _target, ..] = args else {
        return None;
    };
    let makes = command == "interp"
        && sub.as_literal() == Some("alias")
        && path.as_literal().is_some_and(str::is_empty);
    name.as_literal().filter(|_| makes)
}

// ── running ──────────────────────────────────────────────────────────────

pub(crate) fn extension(interp: &Shared, vm: &mut VM, id: u16, argc: u8) -> Result<(), TclError> {
    let mut words: Vec<Value> = (0..argc).map(|_| vm.pop()).collect();
    words.reverse();
    let ns = crate::oo::current_ns(interp, &to_tcl_string(&words[0]));
    let args: Vec<String> = words[1..].iter().map(to_tcl_string).collect();
    let value = if id == ext::UNKNOWN {
        return Err(TclError::plain(format!(
            "invalid command name \"{}\"",
            args.first().map_or("", String::as_str)
        )));
    } else {
        interp_cmd(interp, vm, &ns, &args)?
    };
    vm.push(value);
    Ok(())
}

fn text(s: impl Into<String>) -> Value {
    Value::Str(Arc::new(s.into()))
}

fn wrong_args(usage: &str) -> TclError {
    coded(
        format!("wrong # args: should be \"interp {usage}\""),
        "TCL WRONGARGS",
    )
}

/// `GetInterp`: the interpreter a path names, of which there is one.
fn here(path: &str) -> Result<(), TclError> {
    if path.is_empty() {
        return Ok(());
    }
    Err(coded(
        format!("could not find interpreter \"{path}\""),
        &crate::list::join(&["TCL", "LOOKUP", "INTERP", path]),
    ))
}

/// The one optional path of a query.
fn only_path(args: &[String], usage: &str) -> Result<(), TclError> {
    match args {
        [] => Ok(()),
        [path] => here(path),
        _ => Err(wrong_args(usage)),
    }
}

/// `Tcl_InterpObjCmd`.
fn interp_cmd(interp: &Shared, vm: &mut VM, ns: &str, args: &[String]) -> Result<Value, TclError> {
    let Some((sub, args)) = args.split_first() else {
        return Err(wrong_args("cmd ?arg ...?"));
    };
    // `slaves` is the older spelling of `children`, which the message leaves out.
    let sub = match sub.as_str() {
        "slaves" => "children",
        written => {
            SUBCOMMANDS[crate::cmd_prefix::index_from(written, SUBCOMMANDS, "option")
                .map_err(TclError::plain)?]
        }
    };
    match sub {
        "alias" => alias_cmd(interp, ns, args).map(text),
        "aliases" => {
            only_path(args, "aliases ?path?")?;
            let tokens: Vec<String> = lock(interp).interp_aliases.table.keys().cloned().collect();
            Ok(text(crate::list::join(&tokens)))
        }
        "children" => only_path(args, "children ?path?").map(|()| text("")),
        "hidden" => only_path(args, "hidden ?path?").map(|()| text("")),
        "issafe" => only_path(args, "issafe ?path?").map(|()| text("0")),
        "exists" => match args {
            [] => Ok(text("1")),
            [path] => Ok(text(if path.is_empty() { "1" } else { "0" })),
            _ => Err(wrong_args("exists ?path?")),
        },
        "bgerror" => bgerror_cmd(interp, args).map(text),
        "eval" => {
            let [path, script @ ..] = args else {
                return Err(wrong_args("eval path arg ?arg ...?"));
            };
            if script.is_empty() {
                return Err(wrong_args("eval path arg ?arg ...?"));
            }
            here(path)?;
            let words: Vec<Value> = std::iter::once("eval")
                .chain(script.iter().map(String::as_str))
                .map(text)
                .collect();
            crate::procs::call_in_place(interp, vm, &words, ns)
        }
        _ => Err(TclError::plain(format!(
            "\"interp {sub}\" is not supported yet: there are no child interpreters"
        ))),
    }
}

/// `interp bgerror path ?cmdPrefix?` (`ChildBgerror`): the command background
/// errors are handed to.
fn bgerror_cmd(interp: &Shared, args: &[String]) -> Result<String, TclError> {
    let (path, prefix) = match args {
        [path] => (path, None),
        [path, prefix] => (path, Some(prefix)),
        _ => return Err(wrong_args("bgerror path ?cmdPrefix?")),
    };
    here(path)?;
    let mut state = lock(interp);
    if let Some(prefix) = prefix {
        if !matches!(crate::list::split(prefix), Ok(words) if !words.is_empty()) {
            return Err(coded(
                "cmdPrefix must be list of length >= 1".to_string(),
                "TCL OPERATION INTERP BGERRORFORMAT",
            ));
        }
        state.afters.handler = Some(prefix.clone());
    }
    let handler = state.afters.handler.clone();
    Ok(handler.unwrap_or_else(|| "::tcl::Bgerror".to_string()))
}

/// `interp alias`, in its three forms.
fn alias_cmd(interp: &Shared, ns: &str, args: &[String]) -> Result<String, TclError> {
    const USAGE: &str = "alias childPath childCmd ?parentPath parentCmd? ?arg ...?";
    let [path, name, target @ ..] = args else {
        return Err(wrong_args(USAGE));
    };
    here(path)?;
    match target {
        [] => Ok(lock(interp)
            .interp_aliases
            .table
            .get(name)
            .map(|alias| crate::list::join(&alias.prefix))
            .unwrap_or_default()),
        [target] if target.is_empty() => delete(interp, name),
        [_] => Err(wrong_args(USAGE)),
        [target_path, prefix @ ..] => {
            here(target_path)?;
            create(interp, ns, name, prefix)
        }
    }
}

/// `AliasDelete`.
fn delete(interp: &Shared, name: &str) -> Result<String, TclError> {
    let mut state = lock(interp);
    let Some(alias) = state.interp_aliases.table.remove(name) else {
        return Err(coded(
            format!("alias \"{name}\" not found"),
            &crate::list::join(&["TCL", "LOOKUP", "ALIAS", name]),
        ));
    };
    state.ns.forget_command(&alias.command);
    Ok(String::new())
}

/// `AliasCreate`.
fn create(interp: &Shared, ns: &str, name: &str, prefix: &[String]) -> Result<String, TclError> {
    // `Tcl_CreateObjCommand` puts a simple name in the global namespace.
    let fqn = resolve(if name.contains("::") { ns } else { "::" }, name);
    crate::coro::displace(interp, &fqn);
    let mut state = lock(interp);
    state.commands.remove(store_key(&fqn));
    state.ns.define(&fqn);
    if crate::names::is_command(store_key(&fqn)) {
        state.ns.replace_builtin(&fqn);
    }
    // A token a renamed alias still has is told apart by a prefix.
    let mut token = name.to_string();
    while state.interp_aliases.table.contains_key(&token) {
        token.insert_str(0, "::");
    }
    let alias = Alias {
        command: fqn.clone(),
        prefix: prefix.to_vec(),
    };
    state.interp_aliases.table.insert(token.clone(), alias);
    if let Err(e) = prevent_loop(&state, &fqn, name) {
        state.interp_aliases.table.remove(&token);
        state.ns.forget_command(&fqn);
        return Err(e);
    }
    Ok(token)
}

/// Call the alias the command `name`, written in namespace `ns`, reaches; `None`
/// when it reaches none.
pub(crate) fn try_alias(
    interp: &Shared,
    vm: &mut VM,
    name: &str,
    ns: Option<&str>,
    args: &[Value],
) -> Option<Result<Value, TclError>> {
    let prefix = {
        let state = lock(interp);
        if state.interp_aliases.table.is_empty() {
            return None;
        }
        let fqn = which_command(&state.ns, ns.unwrap_or("::"), name)?;
        // An imported command is the one it was imported from.
        let origin = state.ns.command(&fqn).map_or(&fqn, |entry| &entry.origin);
        state.interp_aliases.at(origin)?.prefix.clone()
    };
    let words: Vec<Value> = prefix
        .iter()
        .map(text)
        .chain(args.iter().cloned())
        .collect();
    let declared = crate::cmd_scope::running_declared(vm);
    let outcome = crate::procs::call_sync(interp, vm, &words, Some("::"), Some(&declared));
    Some(outcome.map_err(|e| e.usage_of(&prefix, name)))
}
