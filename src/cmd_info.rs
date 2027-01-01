//! `info` — interpreter introspection.
//!
//! Every subcommand here answers what tclsh 9.0.4 answers, measured rather than
//! read from the manual. Two carry most of the weight in real scripts:
//!
//! * **`info exists`** is how a script asks about a variable *without* reading
//!   it. That distinction is load-bearing now that an unset read raises
//!   (`can't read "x": no such variable`, through fusevm's undef hook), so this
//!   reaches the variable's place and *peeks* — the same non-growing read
//!   `array exists` uses, because asking whether a variable is set must not
//!   create it.
//! * **`info complete`** is how a REPL knows a command has ended. tclsh answers
//!   0 only for input that is genuinely unterminated — an open brace, bracket or
//!   quote. Input that is *malformed but closed* is complete: `puts }extra`,
//!   `{a}x` and `set x "a"b` are all 1, and so is a trailing backslash. That
//!   maps exactly onto which parse errors mean "more input would help".
//!
//! What a procedure's signature answers — `info args`, `info body`, `info
//! default` — comes from the interpreter's run-time command table, which every
//! `proc` binds with its argument list and body text when it runs: the name is
//! resolved when the command runs, as `TclFindProc` resolves it, so a computed
//! name, a procedure another chunk defined and an ahead-of-time binary all
//! answer as tclsh does.
//!
//! `locals` and `vars` inside a procedure are answered in two halves, because
//! neither half can answer alone. Which names the frame *has* is a property of
//! the body, known only while compiling — a local is a slot, and a slot's name
//! is not in the built chunk's variable table. Which of them are *set* is a
//! property of the running frame. So the compiler bakes the candidates and their
//! places into the chunk and `ext::NAMES` keeps the ones that are set, which is
//! what tclsh answers (measured: `proc p {} {set l 1; info locals}` is `l`, and
//! `proc p {} {info locals}` is empty).
//!
//! `loaded`, `cmdcount`, `cmdtype` and `info errorstack` naming another
//! interpreter are refused by name — see `why_refused` and BUGS.md.

use std::sync::Arc;

use fusevm::{Op, Value, VM};

use crate::assoc::{element_map, place_of};
use crate::compiler::{CompileError, Compiler, Place};
use crate::parser::Word;
use crate::runtime::to_tcl_string;

/// Extension opcode ids owned by this module. The base is declared with every
/// other module's in [`crate::compiler::ext`]; [`crate::runtime`] dispatches by
/// range from the highest base down, so this arm sits above `REGEXP_BASE`.
pub mod ext {
    pub use crate::compiler::ext::INFO_BASE as BASE;
    /// `[place]`, or `[place, index]` when `arg` is 1 — whether the variable is
    /// set, without reading it.
    pub const EXISTS: u16 = BASE;
    /// `[script]` → 1 unless the text is unterminated.
    pub const COMPLETE: u16 = BASE + 1;
    /// `[pattern, given]` → the matching names, sorted. `arg` selects the set:
    /// 0 commands, 1 procs, 2 globals, 3 vars.
    pub const NAMES: u16 = BASE + 2;
    /// `[procName]` → its formal parameters.
    pub const ARGS: u16 = BASE + 3;
    /// `[procName, argName, place]` → 1 when that parameter has a default, which
    /// it stores in the variable; 0 otherwise, storing the empty string.
    pub const DEFAULT: u16 = BASE + 4;
    /// One string about the interpreter; `arg` selects which — see
    /// `super::describe`.
    pub const ABOUT: u16 = BASE + 5;
    pub const SET_SCRIPT: u16 = BASE + 6;
    /// `info level` → the number of procedure activations on the stack.
    pub const LEVEL: u16 = BASE + 7;
    /// `[procName]` → its body's source text.
    pub const BODY: u16 = BASE + 8;
    /// `expr`'s math functions, for `info functions`. A constant of the build,
    /// but the list lives in [`crate::expr_math`] and is read from there rather
    /// than copied, so it cannot fall behind that table.
    pub const FUNCTIONS: u16 = BASE + 9;
    /// `info frame ?number?`: `[number]` when `arg` is 1. Dispatched from
    /// [`crate::runtime`], which can see how many scripts are running.
    pub const FRAME: u16 = BASE + 10;
    /// `[name, known, registry]` → whether `name` is a constant: `known` when the
    /// compiler saw the `const`, `registry` when the interpreter's global
    /// constants are to be asked as well.
    pub const CONSTANT: u16 = BASE + 11;
    /// `[pattern, locals, registry]` → the constants' names matching `pattern`.
    pub const CONSTS: u16 = BASE + 12;
}

/// Which set of names [`ext::NAMES`] reports.
pub(crate) const COMMANDS: u8 = 0;
pub(crate) const PROCS: u8 = 1;
pub(crate) const GLOBALS: u8 = 2;
pub(crate) const VARS: u8 = 3;
/// The candidates the compiler pushed, kept only where the variable each names
/// is set right now — `info locals`, and `info vars` inside a procedure body.
pub(crate) const SET_OF: u8 = 4;
/// `info locals` asked from a script that is *not* a procedure body — a nested
/// script an `eval`, `uplevel` or `subst` is running. Which frame it belongs to
/// is only known when it runs, so the names come from the projection in effect
/// rather than from the lowering; see [`crate::runtime::State::frame_locals`].
pub(crate) const FRAME_LOCALS: u8 = 5;

/// The place operand [`SET_OF`] uses for a candidate whose *existence* is not a
/// question: a name `global`, `variable` or `upvar` bound into the frame is
/// visible whether or not it holds anything yet.
///
/// `i64::MIN` cannot collide with a real place: the most negative one a slot
/// encodes is `-65536`, and a link's is that less `Place::LINK_BIAS`.
pub(crate) const ALWAYS: i64 = i64::MIN;

/// Which string [`ext::ABOUT`] reports.
const SCRIPT: u8 = 0;
const EXECUTABLE: u8 = 1;
const HOSTNAME: u8 = 2;
const LIBRARY: u8 = 3;
const SHAREDLIBEXTENSION: u8 = 4;
const ERRORSTACK: u8 = 5;

/// The Tcl language version this frontend implements.
///
/// Not tclrs's own version — `tclrs --version` is that. A script branches on
/// `info tclversion` to decide whether a *language* feature is available, so
/// answering with the crate version would make every such test wrong.
const TCL_VERSION: &str = "9.0";
pub(crate) const TCL_PATCHLEVEL: &str = "9.0.4";

/// Every `info` subcommand tclsh 9.0.4 has, in the order it lists them when it
/// refuses one. Listed whole even where this frontend refuses the subcommand,
/// because the *message* is what a script sees and it should be tclsh's.
pub(crate) const SUBCOMMANDS: &[&str] = &[
    "args",
    "body",
    "class",
    "cmdcount",
    "cmdtype",
    "commands",
    "complete",
    "constant",
    "consts",
    "coroutine",
    "default",
    "errorstack",
    "exists",
    "frame",
    "functions",
    "globals",
    "hostname",
    "level",
    "library",
    "loaded",
    "locals",
    "nameofexecutable",
    "object",
    "patchlevel",
    "procs",
    "script",
    "sharedlibextension",
    "tclversion",
    "vars",
];

// ── compiling ────────────────────────────────────────────────────────────

impl Compiler {
    /// `info subcommand ?argument ...?`.
    ///
    /// The subcommand must be a literal, as it is for every ensemble here: the
    /// lowering differs per subcommand, so a computed one has no single shape.
    pub(crate) fn cmd_info(&mut self, args: &[Word]) -> Result<(), CompileError> {
        let Some((head, rest)) = args.split_first() else {
            return self.error("wrong # args: should be \"info subcommand ?arg ...?\"");
        };
        let Some(sub) = head.as_literal() else {
            // Deferrable: tclsh dispatches an ensemble on its subcommand when
            // the command runs, so `if {0} {info $x}` costs a script nothing
            // there. See [`Compiler::literal_of`], which the other ensembles
            // reach the same refusal through.
            return Err(
                self.deferrable_err("the subcommand of \"info\" must be a literal in this phase")
            );
        };
        let sub = resolve(sub).map_err(|msg| self.err(msg))?;

        match sub {
            "coroutine" => self.info_coroutine(rest),
            "exists" => self.info_exists(rest),
            "complete" => self.info_one(rest, ext::COMPLETE, "info complete command"),
            "args" => self.info_proc(rest, ext::ARGS, "info args procname"),
            "body" => self.info_proc(rest, ext::BODY, "info body procname"),
            "default" => self.info_default(rest),
            "commands" => self.info_names(rest, COMMANDS, "info commands ?pattern?"),
            "procs" => self.info_names(rest, PROCS, "info procs ?pattern?"),
            "globals" => self.info_names(rest, GLOBALS, "info globals ?pattern?"),
            // Inside a procedure the answer is what the *frame* can see: its
            // locals and the names `global`, `variable` and `upvar` bound into
            // it. At the script's own level it is every variable the interpreter
            // holds, which is `info globals`.
            "vars" if self.scope.is_some() => {
                let visible = self.visible_names();
                self.info_candidates(rest, visible, "info vars ?pattern?")
            }
            "vars" => self.info_names(rest, VARS, "info vars ?pattern?"),
            // Inside a body the candidates are the ones the lowering reached. A
            // nested script has no scope of its own to list, and the frame it
            // will be projected into is not something its compiler can know, so
            // the answer is deferred to the run.
            "locals" if self.scope.is_some() => {
                let locals = self.local_names();
                self.info_candidates(rest, locals, "info locals ?pattern?")
            }
            "locals" => self.info_names(rest, FRAME_LOCALS, "info locals ?pattern?"),
            "level" => self.info_level(rest),
            "frame" => self.info_frame(rest),
            "constant" => match rest {
                [name] => {
                    let Some(crate::assoc::Target::Scalar(written)) = crate::assoc::target_of(name)
                    else {
                        return self.error("info constant needs a variable name written out");
                    };
                    let known = i64::from(self.is_const(&written));
                    let registry = i64::from(self.consults_registry(&written));
                    self.push_str(&written);
                    self.emit(Op::LoadInt(known), 1);
                    self.emit(Op::LoadInt(registry), 1);
                    self.emit(Op::Extended(ext::CONSTANT, 0), -2);
                    Ok(())
                }
                _ => self.error("wrong # args: should be \"info constant varName\""),
            },
            "consts" => {
                let pattern = match rest {
                    [] => None,
                    [p] => Some(p),
                    _ => return self.error("wrong # args: should be \"info consts ?pattern?\""),
                };
                match pattern {
                    Some(p) => self.word(p)?,
                    None => self.push_str("*"),
                }
                let mut locals: Vec<String> = self
                    .scope
                    .as_ref()
                    .map(|s| s.consts.iter().cloned().collect())
                    .unwrap_or_default();
                locals.sort();
                let locals = crate::list::join(&locals);
                self.push_str(&locals);
                let registry = i64::from(self.scope.is_none());
                self.emit(Op::LoadInt(registry), 1);
                self.emit(Op::Extended(ext::CONSTS, 0), -2);
                Ok(())
            }
            "functions" => self.info_about_list(rest, ext::FUNCTIONS, "info functions ?pattern?"),
            "tclversion" => self.info_literal(rest, TCL_VERSION, "info tclversion"),
            "patchlevel" => self.info_literal(rest, TCL_PATCHLEVEL, "info patchlevel"),
            "script" => match rest {
                [] => self.info_about(rest, SCRIPT, "info script ?filename?"),
                [name] => {
                    self.word(name)?;
                    self.emit(Op::Extended(ext::SET_SCRIPT, 0), 0);
                    Ok(())
                }
                _ => self.error("wrong # args: should be \"info script ?filename?\""),
            },
            "nameofexecutable" => self.info_about(rest, EXECUTABLE, "info nameofexecutable"),
            "hostname" => self.info_about(rest, HOSTNAME, "info hostname"),
            "library" => self.info_about(rest, LIBRARY, "info library"),
            "sharedlibextension" => {
                self.info_about(rest, SHAREDLIBEXTENSION, "info sharedlibextension")
            }
            // `info errorstack ?interp?`: the `-errorstack` of the error a
            // `catch` (or anything built on one) last took. There is one
            // interpreter, so only the form that names none is answered.
            "errorstack" => match rest {
                [] => self.info_about(rest, ERRORSTACK, "info errorstack ?interp?"),
                [_] => self
                    .error("info errorstack is not supported yet: there are no other interpreters"),
                _ => self.error("wrong # args: should be \"info errorstack ?interp?\""),
            },
            // TclOO plugs its two ensembles into `info` (`TclOOInitInfo`).
            "object" => self.call_runtime_scoped("oo::InfoObject", rest),
            "class" => self.call_runtime_scoped("oo::InfoClass", rest),
            // Present in the message above, absent here, and refused by name
            // rather than mis-answered.
            other => self.error(format!(
                "info {other} is not supported yet: {}",
                why_refused(other)
            )),
        }
    }

    /// `info exists varName` — the one subcommand that must not read.
    fn info_exists(&mut self, args: &[Word]) -> Result<(), CompileError> {
        let [target] = args else {
            return self.error("wrong # args: should be \"info exists varName\"");
        };
        // `info exists $n` asks about the variable *that name spells*, which is
        // only known when it runs. The op it lowers to creates nothing, for the
        // same reason this one does not.
        let Some(target) = crate::assoc::target_of(target) else {
            return self.dyn_exists(target);
        };
        match target {
            crate::assoc::Target::Scalar(name) => {
                let place = self.var_place_operand(&name);
                self.emit(Op::LoadInt(place), 1);
                self.emit(Op::Extended(ext::EXISTS, 0), 0);
            }
            crate::assoc::Target::Elem { name, index } => {
                let place = self.var_place_operand(&name);
                self.emit(Op::LoadInt(place), 1);
                self.index_value(&index)?;
                self.emit(Op::Extended(ext::EXISTS, 1), -1);
            }
        }
        Ok(())
    }

    /// A subcommand taking exactly one word, evaluated and handed to `id`.
    fn info_one(&mut self, args: &[Word], id: u16, usage: &str) -> Result<(), CompileError> {
        let [only] = args else {
            return self.error(format!("wrong # args: should be \"{usage}\""));
        };
        self.word(only)?;
        self.emit(Op::Extended(id, 0), 0);
        Ok(())
    }

    /// `info args` and `info body`: the namespace being compiled, then the name,
    /// because the name is resolved when the command runs, from there first.
    fn info_proc(&mut self, args: &[Word], id: u16, usage: &str) -> Result<(), CompileError> {
        let [only] = args else {
            return self.error(format!("wrong # args: should be \"{usage}\""));
        };
        let here = self.ns.current.clone();
        self.push_str(&here);
        self.word(only)?;
        self.emit(Op::Extended(id, 0), -1);
        Ok(())
    }

    /// `info default procname arg varname`.
    fn info_default(&mut self, args: &[Word]) -> Result<(), CompileError> {
        let [proc_w, arg_w, var_w] = args else {
            return self.error("wrong # args: should be \"info default procname arg varname\"");
        };
        // The default is *written* into the third argument, so it names a
        // variable, and an array element is a variable: `info default p a arr(k)`
        // is what a script inspecting a whole signature writes.
        let target = self.target_of(var_w)?;
        let here = self.ns.current.clone();
        self.push_str(&here);
        self.word(proc_w)?;
        self.word(arg_w)?;
        match target {
            crate::assoc::Target::Scalar(name) => {
                let place = self.var_place_operand(&name);
                self.emit(Op::LoadInt(place), 1);
                self.emit(Op::Extended(ext::DEFAULT, 0), -3);
            }
            crate::assoc::Target::Elem { name, index } => {
                self.index_value(&index)?;
                let place = self.var_place_operand(&name);
                self.emit(Op::LoadInt(place), 1);
                self.emit(Op::Extended(ext::DEFAULT, 1), -4);
            }
        }
        Ok(())
    }

    /// `info level ?number?` — the number of procedure activations on the stack,
    /// or the command that entered level `number`.
    ///
    /// The second form is checked as `InfoLevelCmd` checks it — an integer, and a
    /// level that exists — so a bad level is tclsh's `bad level "N"`. A level
    /// that does exist is refused when the op runs: a call site pushes the actual
    /// arguments and nothing that names the command, so the record does not exist
    /// to be read back.
    fn info_level(&mut self, args: &[Word]) -> Result<(), CompileError> {
        match args {
            [] => {
                self.emit(Op::Extended(ext::LEVEL, 0), 1);
            }
            [number] => {
                self.word(number)?;
                self.emit(Op::Extended(ext::LEVEL, 1), 0);
            }
            _ => return self.error("wrong # args: should be \"info level ?number?\""),
        }
        Ok(())
    }

    /// `info frame ?number?` — the number of the current frame, or what is known
    /// about frame `number`.
    fn info_frame(&mut self, args: &[Word]) -> Result<(), CompileError> {
        match args {
            [] => {
                self.emit(Op::Extended(ext::FRAME, 0), 1);
            }
            [number] => {
                self.word(number)?;
                self.emit(Op::Extended(ext::FRAME, 1), 0);
            }
            _ => return self.error("wrong # args: should be \"info frame ?number?\""),
        }
        Ok(())
    }

    /// `info functions ?pattern?` — a list this build knows, filtered at run
    /// time so the pattern may be computed.
    fn info_about_list(&mut self, args: &[Word], id: u16, usage: &str) -> Result<(), CompileError> {
        match args {
            [] => self.push_str("*"),
            [pattern] => self.word(pattern)?,
            _ => return self.error(format!("wrong # args: should be \"{usage}\"")),
        }
        self.emit(Op::Extended(id, 0), 0);
        Ok(())
    }

    /// The locals of the body being lowered, for `info locals`.
    ///
    /// A local is allocated a slot the first time the body *mentions* it, so a
    /// local whose only mention stands after this `info locals` is not listed —
    /// tclsh lists it only once it is set, which is the same set for every body
    /// that assigns before it asks. Recorded in BUGS.md.
    fn local_names(&self) -> Vec<String> {
        let Some(scope) = self.scope.as_ref() else {
            return Vec::new();
        };
        let mut names: Vec<(u16, String)> = scope
            .locals
            .iter()
            .filter(|(name, _)| !name.starts_with('\u{0}'))
            .map(|(name, slot)| (*slot, name.clone()))
            .collect();
        // The compiled locals, in the order the body first names them.
        names.sort();
        names.into_iter().map(|(_, name)| name).collect()
    }

    /// Every name the running body can reach: its locals, plus the ones
    /// `global`, `variable` and `upvar` bound into the frame.
    fn visible_names(&self) -> Vec<String> {
        let Some(scope) = self.scope.as_ref() else {
            return Vec::new();
        };
        let mut names = self.local_names();
        names.extend(scope.globals.iter().cloned());
        names.extend(scope.aliases.keys().cloned());
        names.extend(scope.links.keys().cloned());
        names.sort();
        names.dedup();
        names
    }

    /// `info locals ?pattern?` and `info vars ?pattern?` inside a body: the
    /// candidate names and where each lives, then the pattern.
    fn info_candidates(
        &mut self,
        args: &[Word],
        candidates: Vec<String>,
        usage: &str,
    ) -> Result<(), CompileError> {
        let declared = self.declared_names();
        let places: Vec<String> = candidates
            .iter()
            .map(|name| {
                if declared.contains(name) {
                    ALWAYS.to_string()
                } else {
                    self.var_place(name).encode().to_string()
                }
            })
            .collect();
        self.push_str(&crate::list::join(&candidates));
        self.push_str(&crate::list::join(&places));
        match args {
            [] => self.push_str("*"),
            [pattern] => self.word(pattern)?,
            _ => return self.error(format!("wrong # args: should be \"{usage}\"")),
        }
        self.emit(Op::Extended(ext::NAMES, SET_OF), -2);
        Ok(())
    }

    /// The names the body *declared* rather than allocated a slot for. Their
    /// visibility is not a question about a slot's contents.
    fn declared_names(&self) -> std::collections::HashSet<String> {
        let Some(scope) = self.scope.as_ref() else {
            return std::collections::HashSet::new();
        };
        scope
            .globals
            .iter()
            .cloned()
            .chain(scope.aliases.keys().cloned())
            .chain(scope.links.keys().cloned())
            .collect()
    }

    /// `info commands|procs|globals|vars ?pattern?`.
    fn info_names(&mut self, args: &[Word], which: u8, usage: &str) -> Result<(), CompileError> {
        // The namespace being compiled goes first: `info commands` and `info procs`
        // answer for the current namespace, which only the compiler knows.
        let here = self.ns.current.clone();
        self.push_str(&here);
        match args {
            [] => {
                self.push_empty();
                self.emit(Op::LoadInt(0), 1);
            }
            [pattern] => {
                self.word(pattern)?;
                self.emit(Op::LoadInt(1), 1);
            }
            _ => return self.error(format!("wrong # args: should be \"{usage}\"")),
        }
        self.emit(Op::Extended(ext::NAMES, which), -2);
        Ok(())
    }

    /// A subcommand whose answer is a constant of this build.
    fn info_literal(&mut self, args: &[Word], text: &str, usage: &str) -> Result<(), CompileError> {
        if !args.is_empty() {
            return self.error(format!("wrong # args: should be \"{usage}\""));
        }
        self.push_str(text);
        Ok(())
    }

    /// A subcommand whose answer the run knows and the compiler does not.
    fn info_about(&mut self, args: &[Word], which: u8, usage: &str) -> Result<(), CompileError> {
        if !args.is_empty() {
            return self.error(format!("wrong # args: should be \"{usage}\""));
        }
        self.emit(Op::Extended(ext::ABOUT, which), 1);
        Ok(())
    }
}

/// Resolve a possibly-abbreviated subcommand, refusing an ambiguous prefix the
/// way the reference interpreter does.
///
/// The list is tclsh's whole set, so the refusal names what tclsh names even for
/// a subcommand this frontend goes on to decline — a script reading the message
/// should not be told the language is smaller than it is.
fn resolve(given: &str) -> Result<&'static str, String> {
    if let Some(exact) = SUBCOMMANDS.iter().find(|s| **s == given) {
        return Ok(exact);
    }
    let hits: Vec<&&str> = SUBCOMMANDS
        .iter()
        .filter(|s| s.starts_with(given))
        .collect();
    match hits.as_slice() {
        [one] => Ok(**one),
        // Worded as the ensemble machinery in `assoc` words it, down to the
        // Oxford comma before the last name, because a script may match on it.
        _ => Err(format!(
            "unknown or ambiguous subcommand \"{given}\": must be {}, or {}",
            SUBCOMMANDS[..SUBCOMMANDS.len() - 1].join(", "),
            SUBCOMMANDS[SUBCOMMANDS.len() - 1]
        )),
    }
}

/// Why a subcommand tclsh has is refused here. Named individually so the
/// message says what is missing rather than that something is.
fn why_refused(sub: &str) -> &'static str {
    match sub {
        "loaded" => "loadable extensions are not implemented",
        "cmdcount" | "cmdtype" => "the interpreter does not keep it",
        _ => "not built yet",
    }
}

// ── running ──────────────────────────────────────────────────────────────

/// Execute one of this module's ops.
pub(crate) fn extension(vm: &mut VM, id: u16, arg: u8) -> Result<(), String> {
    match id {
        ext::EXISTS => {
            let index = if arg == 1 {
                Some(to_tcl_string(&vm.pop()))
            } else {
                None
            };
            let operand = vm.pop();
            let place = place_of_operand(&operand)?;
            let set = is_set(vm, place, index.as_deref());
            vm.push(Value::Int(i64::from(set)));
            Ok(())
        }
        ext::COMPLETE => {
            let text = to_tcl_string(&vm.pop());
            vm.push(Value::Int(i64::from(is_complete(&text))));
            Ok(())
        }
        // `ext::NAMES` never arrives here: `crate::runtime`'s extension handler
        // takes it, because `info globals` can only be answered from the
        // interpreter's own variable table and this function has just a VM.
        ext::NAMES => Err("info names op reached the module handler".to_string()),
        ext::ARGS | ext::BODY | ext::DEFAULT => {
            Err("info proc op reached the module handler".to_string())
        }
        ext::LEVEL if arg == 0 => {
            vm.push(Value::Int(crate::runtime::current_level(vm)));
            Ok(())
        }
        ext::LEVEL => {
            let written = to_tcl_string(&vm.pop());
            let mut level = crate::list::wide(&written)?;
            let current = crate::runtime::current_level(vm);
            let bad = || format!("bad level \"{written}\"");
            if level <= 0 {
                if current == 0 {
                    return Err(bad());
                }
                level += current;
            }
            if level < 1 || level > current {
                return Err(bad());
            }
            vm.push(Value::Str(Arc::new(crate::list::join(&level_words(
                vm, level,
            )))));
            Ok(())
        }
        ext::SET_SCRIPT => {
            // Returns the name it was given, as tclsh does, so
            // `set old [info script $new]` is a swap.
            let name = to_tcl_string(&vm.pop());
            crate::runtime::note_script(&name);
            vm.push(Value::Str(Arc::new(name)));
            Ok(())
        }
        ext::ABOUT => {
            let text = describe(arg)?;
            vm.push(Value::Str(Arc::new(text)));
            Ok(())
        }
        other => Err(format!("unknown info op {other}")),
    }
}

/// `info functions pattern`: the commands of `::tcl::mathfunc`.
pub(crate) fn functions_op(interp: &crate::runtime::Shared, vm: &mut VM) {
    let pattern = to_tcl_string(&vm.pop());
    let state = interp.lock().expect("interpreter lock");
    let mut names = state.ns.functions();
    names.retain(|name| crate::list::glob_match(&pattern, name));
    vm.push(Value::Str(Arc::new(crate::list::join(&names))));
}

/// `info args`, `info body` and `info default`: the procedure is found as
/// `TclFindProc` finds it — the command the name resolves to from the namespace
/// the command was written in, through an import to its origin — in the
/// interpreter's run-time command table, which every `proc` binds when it runs.
/// So a procedure not yet defined, or renamed away, is `isn't a procedure`, and
/// an ahead-of-time binary answers what the interpreter answers.
pub(crate) fn proc_op(
    interp: &crate::runtime::Shared,
    vm: &mut VM,
    id: u16,
    arg: u8,
) -> Result<(), String> {
    let place = (id == ext::DEFAULT).then(|| place_of(vm));
    let index = (id == ext::DEFAULT && arg == 1).then(|| to_tcl_string(&vm.pop()));
    let arg_name = (id == ext::DEFAULT).then(|| to_tcl_string(&vm.pop()));
    let name = to_tcl_string(&vm.pop());
    let here = crate::oo::current_ns(interp, &to_tcl_string(&vm.pop()));
    let sig = crate::procs::find_proc(interp, &here, &name)
        .ok_or_else(|| format!("\"{name}\" isn't a procedure"))?;
    let answer = match (id, arg_name) {
        (ext::ARGS, _) => {
            let names: Vec<String> = sig.params.iter().map(|p| p.name.clone()).collect();
            crate::list::join(&names)
        }
        (ext::BODY, _) => sig.body.clone().unwrap_or_default(),
        (_, Some(arg_name)) => {
            let param = sig
                .params
                .iter()
                .find(|p| p.name == arg_name)
                .ok_or_else(|| {
                    format!("procedure \"{name}\" doesn't have an argument \"{arg_name}\"")
                })?;
            let place = place.expect("info default pushed a place");
            let written = Value::Str(Arc::new(param.default.clone().unwrap_or_default()));
            match index {
                Some(index) => {
                    element_map(vm, place)
                        .ok_or_else(|| format!("can't set \"{index}\": variable isn't array"))?
                        .insert(index, written);
                }
                None => {
                    if let Some(cell) = crate::runtime::var_cell(vm, place) {
                        *cell = written;
                    }
                }
            }
            vm.push(Value::Int(i64::from(param.default.is_some())));
            return Ok(());
        }
        _ => return Err(format!("unknown info op {id}")),
    };
    vm.push(Value::Str(Arc::new(answer)));
    Ok(())
}

/// [`place_of`] for an operand already off the stack.
fn place_of_operand(operand: &Value) -> Result<Place, String> {
    match operand {
        Value::Int(raw) => Ok(Place::decode(*raw)),
        other => Err(format!("not a variable place: {other:?}")),
    }
}

/// Whether the variable at `place` — or its element `index` — is set.
///
/// A *peek*, never a read: `Value::Undef` is how an unset variable arrives, and
/// growing the storage to look would make the question create its own answer.
fn is_set(vm: &VM, place: Place, index: Option<&str>) -> bool {
    let Some(index) = index else {
        // The whole variable, which is the same peek every other op that asks
        // makes — including the one that follows an `upvar` link.
        return crate::runtime::var_is_set(vm, place);
    };
    // One element, through the same peek `array exists` and `array names` make —
    // which follows an `upvar` link, so `upvar 1 a b` followed by
    // `info exists b(k)` asks about the caller's array.
    crate::assoc::element_is_set(vm, place, index)
}

/// Whether `text` is a complete command — tclsh's rule, measured.
///
/// 0 only when more input could finish it: an open brace, bracket or quote.
/// Text that is closed but malformed is complete — `puts }extra`, `{a}x` and
/// `set x "a"b` are all 1 in tclsh, and so is a trailing backslash.
fn is_complete(text: &str) -> bool {
    match crate::parser::parse(text) {
        Ok(_) => true,
        Err(e) => !unterminated(&e.msg),
    }
}

/// Whether a parse error means the input simply stopped early.
fn unterminated(msg: &str) -> bool {
    msg.starts_with("missing close-brace")
        || msg.starts_with("missing close-bracket")
        || msg.starts_with("missing \"")
}

/// The one string [`ext::ABOUT`] was asked for.
fn describe(which: u8) -> Result<String, String> {
    Ok(match which {
        SCRIPT => crate::runtime::current_script(),
        EXECUTABLE => std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        HOSTNAME => hostname(),
        // tclsh answers with the directory of its script library, which is
        // whatever `tcl_library` holds; with that variable gone it raises this
        // exact message. tclrs has no script library at all — nothing here reads
        // `init.tcl` — so it is permanently in the state tclsh describes this
        // way, and raising what tclsh raises beats inventing a path that holds
        // nothing or an empty string tclsh never returns.
        // The suffix a loadable library has on this platform. Both engines are
        // asked on the same platform, so this is the language's answer and not
        // the machine's.
        ERRORSTACK => crate::runtime::last_errorstack(),
        SHAREDLIBEXTENSION => {
            if cfg!(target_os = "macos") {
                ".dylib".to_string()
            } else if cfg!(target_os = "windows") {
                ".dll".to_string()
            } else {
                ".so".to_string()
            }
        }
        _ => return Err("no library has been specified for Tcl".to_string()),
    })
}

fn hostname() -> String {
    // `gethostname` through libc, which is already a dependency: no crate for
    // one call, and `hostname(1)` would be a process per invocation.
    // `c_char` rather than a fixed `i8`: it is signed on x86_64/aarch64-darwin
    // but unsigned on aarch64-linux, so a hardcoded `i8` fails to match
    // `gethostname`'s `*mut c_char` there.
    let mut buf = [0 as libc::c_char; 256];
    // SAFETY: `buf` is 256 bytes and the length passed matches it; the call
    // writes a NUL-terminated name or fails, and a failure leaves `buf` as it
    // was, which is all zeroes.
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr(), buf.len() - 1) };
    if rc != 0 {
        return String::new();
    }
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The variables `Tcl_CreateInterp` and `TclpSetVariables` give every tclsh
/// interpreter before a script runs: `tcl_version`, `tcl_patchLevel`,
/// `tcl_platform` and `env` (`generic/tclBasic.c`, `unix/tclUnixInit.c`).
///
/// `env` is the process environment as it stood when the interpreter was
/// made. tclsh keeps it linked to the environment through a trace, so a write
/// reaches a child process; this frontend starts no child processes, so the
/// copy answers every read a script can make.
pub(crate) fn startup_globals() -> std::collections::HashMap<String, Value> {
    use std::collections::HashMap;
    let str_val = |s: &str| Value::Str(Arc::new(s.to_string()));
    let env: HashMap<String, Value> = std::env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                Value::Str(Arc::new(v.to_string_lossy().into_owned())),
            )
        })
        .collect();
    let (os, os_version, machine) = uname();
    let mut platform: HashMap<String, Value> = HashMap::new();
    for (key, value) in [
        (
            "byteOrder",
            if cfg!(target_endian = "little") {
                "littleEndian"
            } else {
                "bigEndian"
            }
            .to_string(),
        ),
        ("engine", "Tcl".to_string()),
        ("machine", machine),
        ("os", os),
        ("osVersion", os_version),
        ("pathSeparator", ":".to_string()),
        ("platform", "unix".to_string()),
        ("pointerSize", std::mem::size_of::<usize>().to_string()),
        ("user", user_name()),
        ("wordSize", std::mem::size_of::<libc::c_long>().to_string()),
    ] {
        platform.insert(key.to_string(), Value::Str(Arc::new(value)));
    }
    let mut globals = HashMap::new();
    globals.insert("tcl_version".to_string(), str_val(TCL_VERSION));
    globals.insert("tcl_patchLevel".to_string(), str_val(TCL_PATCHLEVEL));
    globals.insert("tcl_platform".to_string(), Value::Hash(platform));
    globals.insert("env".to_string(), Value::Hash(env));
    // `InitFoundation` makes these constants of `::oo` (`generic/tclOO.c`).
    globals.insert("oo::version".to_string(), str_val(crate::oo::TCLOO_VERSION));
    globals.insert(
        "oo::patchlevel".to_string(),
        str_val(crate::oo::TCLOO_PATCHLEVEL),
    );
    globals
}

/// `uname(2)`'s sysname, release and machine — what `TclpSetVariables` copies
/// into `tcl_platform(os)`, `(osVersion)` and `(machine)`.
fn uname() -> (String, String, String) {
    // SAFETY: `utsname` is plain old data, so all-zeroes is a valid value, and
    // `uname` fills each field with a NUL-terminated string or fails.
    let mut u: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut u) } != 0 {
        return (String::new(), String::new(), String::new());
    }
    let field = |f: &[libc::c_char]| {
        let bytes: Vec<u8> = f
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    (field(&u.sysname), field(&u.release), field(&u.machine))
}

/// The login name of the real user, as `TclpGetUserName` finds it through the
/// password database; empty when the uid has no entry.
fn user_name() -> String {
    // SAFETY: `getpwuid` returns NULL or a pointer to a static record whose
    // `pw_name` is a NUL-terminated string, read before any other call could
    // overwrite it.
    unsafe {
        let pw = libc::getpwuid(libc::getuid());
        if pw.is_null() || (*pw).pw_name.is_null() {
            return String::new();
        }
        std::ffi::CStr::from_ptr((*pw).pw_name)
            .to_string_lossy()
            .into_owned()
    }
}

/// The words of the command that entered Tcl level `level` (1 is the outermost
/// procedure call), as `info level N` answers them.
///
/// The words come from the call's own source text when every one of them was
/// written out, which is what the command was; a call that substituted
/// something is rebuilt from the procedure's name and its formals as they stand
/// now — only as many as the call passed, when the call's word count says so —
/// which differs from tclsh when the body assigned to a formal, or when an
/// expanded call left a default standing in for an argument.
fn level_words(vm: &VM, level: i64) -> Vec<String> {
    if level > crate::levels::base() {
        return crate::runtime::frame_of_level(vm, level)
            .map(|at| call_words(vm, at))
            .unwrap_or_default();
    }
    match crate::levels::activation_of(vm, level) {
        // SAFETY: the run is waiting, and the reference ends with this call.
        Some((run, frame)) => call_words(unsafe { crate::levels::waiting_vm(run) }, frame),
        None => Vec::new(),
    }
}

/// The words of the call that pushed `vm.frames[at]`, a procedure activation:
/// what `info level` answers for it and what `-errorstack`'s `CALL` names.
pub(crate) fn call_words(vm: &VM, at: usize) -> Vec<String> {
    let Some(frame) = vm.frames.get(at) else {
        return Vec::new();
    };
    // A method body is a procedure only in how it is compiled; the call that
    // made the level is the command that invoked the method.
    if let Some(words) = frame
        .entry_ip
        .and_then(|entry| crate::oo::method_call_words(&vm.chunk, entry))
    {
        return words;
    }
    // A body run on a VM of its own was called from another chunk, by words the
    // call recorded.
    if frame.return_ip == vm.chunk.ops.len() && at == 1 {
        if let Some(words) = crate::levels::entry_words(vm) {
            return words;
        }
    }
    // The call op of the caller, which the frame remembers the way back to.
    // `return_ip` is the op after the call, so a call that is the chunk's last
    // op returns to `ops.len()` itself.
    let mut argc = None;
    let mut written = None;
    if (1..=vm.chunk.ops.len()).contains(&frame.return_ip) {
        if let Some((text, _, _)) = crate::errinfo::command_at(&vm.chunk, frame.return_ip - 1) {
            if let Some(cmd) = crate::parser::parse(&text)
                .ok()
                .and_then(|script| script.commands.into_iter().next())
            {
                let literal: Option<Vec<String>> = cmd
                    .words
                    .iter()
                    .map(|w| (!w.expand).then(|| w.as_literal().map(str::to_string)))
                    .map(Option::flatten)
                    .collect();
                if let Some(words) = literal {
                    return lambda_call(words);
                }
                written = cmd
                    .words
                    .first()
                    .and_then(|w| w.as_literal())
                    .map(str::to_string);
                // Without an expansion the word count is the argument count,
                // which tells a passed argument from a default the call site
                // filled in.
                if !cmd.words.iter().any(|w| w.expand) {
                    argc = Some(cmd.words.len().saturating_sub(1));
                }
            }
        }
    }
    // Rebuilt: the name and the formals' present values.
    let Some(entry) = frame.entry_ip else {
        return Vec::new();
    };
    let name = vm
        .chunk
        .sub_entries
        .iter()
        .find(|(_, ip)| *ip == entry)
        .and_then(|(idx, _)| vm.chunk.names.get(usize::from(*idx)).cloned())
        .or_else(|| written.clone())
        .unwrap_or_default();
    let mut words = vec![written.unwrap_or_else(|| name.clone())];
    if let Some(params) = crate::runtime::proc_params(vm, &name) {
        let last = params.params.len().saturating_sub(1);
        for (i, (param, _)) in params.params.iter().enumerate() {
            let value = frame.slots.get(i).map(to_tcl_string).unwrap_or_default();
            if i == last && param == "args" {
                words.extend(crate::list::split(&value).unwrap_or_default());
            } else if argc.is_none_or(|n| i < n) {
                words.push(value);
            }
        }
    }
    lambda_call(words)
}

/// A lambda runs as a procedure of a script this crate writes, under a name no
/// script can spell; the command that called it was `apply term arg …`.
fn lambda_call(mut words: Vec<String>) -> Vec<String> {
    if words.first().is_some_and(|w| w.starts_with('\u{0}')) {
        words[0] = "apply".to_string();
        if let Some(term) = crate::errinfo::current_lambda() {
            words.insert(1, term);
        }
    }
    words
}
