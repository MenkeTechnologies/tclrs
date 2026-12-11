//! Differential execution: a script compiled and run on fusevm must print
//! exactly what tclsh prints for the same source.
//!
//! Expectations are never written by hand — each program is executed by both
//! implementations and the output compared byte for byte, so a misreading of
//! Tcl's arithmetic (floored integer division, numeric-preferring comparison,
//! double formatting) fails here rather than becoming a baked-in bug.

use std::path::PathBuf;
use std::process::Command;

const PROGRAMS: &[&str] = &[
    // Assignment and substitution.
    "set x 5\nputs $x",
    "set x 5\nset y $x\nputs \"$x$y\"",
    "set x 5\nputs [set x]",
    "set greeting hello\nputs \"$greeting, world\"",
    "puts [set a 3]",
    // Values that must stay strings even though they look numeric.
    "set x 05\nputs $x",
    "set x 1.10\nputs $x",
    "set x { spaced }\nputs \"<$x>\"",
    // Integer arithmetic, including Tcl's floored division and remainder.
    "puts [expr {1+2*3}]",
    "puts [expr {(1+2)*3}]",
    "puts [expr {-57 / 10}]",
    "puts [expr {-57 % 10}]",
    "puts [expr {57 / -10}]",
    "puts [expr {57 % -10}]",
    "puts [expr {7/2}]",
    "puts [expr {2**10}]",
    "puts [expr {2**3**2}]",
    // Doubles and their formatting.
    "puts [expr {3.0/2}]",
    "puts [expr {1.0/3}]",
    "puts [expr {1.0+1}]",
    "puts [expr {2.0*3}]",
    "puts [expr {0.1+0.2}]",
    "puts [expr {1e300*10}]",
    "puts [expr {1.0e-7/10}]",
    "puts [expr {2**0.5}]",
    // Comparison: numeric when both operands are numeric, string otherwise.
    "puts [expr {10 < 9}]",
    "puts [expr {\"10\" < \"9\"}]",
    "puts [expr {\"abc\" < \"abd\"}]",
    "puts [expr {1 == 1.0}]",
    "puts [expr {\"a\" eq \"a\"}]",
    "puts [expr {\"a\" ne \"b\"}]",
    "puts [expr {\"abc\" lt \"abd\"}]",
    "puts [expr {\"a\" eq \"a\" == 1}]",
    // Logical and bitwise operators.
    "puts [expr {1 && 0}]",
    "puts [expr {0 || 3}]",
    "puts [expr {!5}]",
    "puts [expr {~5}]",
    "puts [expr {-8 >> 1}]",
    "puts [expr {1 << 3}]",
    "puts [expr {6 & 3}]",
    "puts [expr {6 | 3}]",
    "puts [expr {6 ^ 3}]",
    "puts [expr {1 ? 2 : 3}]",
    "puts [expr {0 ? 2 : 3}]",
    // Operands drawn from variables and nested commands.
    "set a 4\nset b 6\nputs [expr {$a*$b}]",
    "set a 4\nputs [expr {[expr {$a+1}] * 2}]",
    "set s abc\nputs [expr {$s eq \"abc\"}]",
    "set x 10\nputs [expr {$x > 3 && $x < 20}]",
    // Radix prefixes.
    "puts [expr {0xff + 1}]",
    "puts [expr {0b1010}]",
    "puts [expr {0o17}]",
    // Control flow.
    "if {1} {puts yes}",
    "if {0} {puts yes} else {puts no}",
    "if {0} {puts a} elseif {1} {puts b} else {puts c}",
    "set x 3\nif {$x > 2} {puts big} else {puts small}",
    "puts [if {1} {expr 41+1}]",
    "set i 0\nwhile {$i < 3} {puts $i; incr i}",
    "set i 0\nwhile {$i < 5} {incr i; if {$i == 3} {break}}\nputs $i",
    "set i 0\nset n 0\nwhile {$i < 5} {incr i; if {$i == 3} {continue}; incr n}\nputs $n",
    "set i 10\nwhile {0} {puts never}\nputs $i",
    "set total 0\nset i 1\nwhile {$i <= 100} {set total [expr {$total + $i}]; incr i}\nputs $total",
    // Loop rotation: every loop is emitted entered-at-its-test and closed by a
    // conditional backward branch, so the test runs before the first iteration
    // and the next test sits below the body. What that moves is where `break`
    // and `continue` land and at what stack depth — these programs pin both.
    "for {set i 0} {$i < 3} {incr i} {puts $i}",
    // tclsh 9 names the fourth word `command` (for.test for-1.1).
    "puts [catch {for {set i 0} {$i<3}} m]:$m",
    // A computed word where `elseif` or `else` may stand is read when the
    // command runs (if.test if-10.5).
    "set e else; set f elseif\nputs [if 0 {} $e {list b}]\nputs [if 0 {} $f 1 {list c}]\nproc p {} {set e else; if 0 {} $e {return d}}\nputs [p]",
    "for {set i 0} {0} {incr i} {puts never}\nputs done",
    "for {set i 0} {$i < 9} {incr i} {if {$i == 4} {break}}\nputs $i",
    "for {set i 0} {$i < 5} {incr i} {if {$i == 2} {continue}; puts $i}",
    "set n 0\nfor {set i 0} {$i < 4} {incr i} {continue; incr n}\nputs \"$i $n\"",
    "puts [for {set i 0} {$i < 2} {incr i} {set x $i}]",
    "foreach x {a b c} {puts $x}",
    "foreach x {} {puts never}\nputs done",
    "foreach x {a b c d} {if {$x eq \"c\"} {break}; puts $x}",
    "foreach x {a b c d} {if {$x eq \"b\"} {continue}; puts $x}",
    "foreach {a b} {1 2 3} {puts \"$a|$b\"}",
    "foreach a {1 2} b {x y} {puts \"$a$b\"}",
    "puts [foreach x {a b} {set y $x}]",
    // Nested rotated loops: the inner loop's exit must not disturb the outer
    // loop's own test, and `break` must leave only the inner one.
    "for {set i 0} {$i < 3} {incr i} {for {set j 0} {$j < 3} {incr j} {if {$j == 1} {break}; puts \"$i$j\"}}",
    "set i 0\nwhile {$i < 3} {incr i; foreach x {a b} {if {$x eq \"b\"} {continue}; puts \"$i$x\"}}",
    "foreach x {1 2 3} {set j 0\nwhile {$j < $x} {incr j}\nputs \"$x:$j\"}",
    // A loop whose body leaves values on the stack per iteration: the exits
    // discard a statically known number of them.
    "set i 0\nwhile {$i < 4} {incr i; if {$i == 2} {continue}; if {$i == 3} {break}; puts $i}\nputs $i",
    // incr and its return value.
    "set i 5\nputs [incr i]",
    "set i 5\nputs [incr i 3]",
    "set i 5\nincr i -2\nputs $i",
    // puts variants.
    "puts -nonewline a\nputs b",
    "puts {}",
    "puts \"\"",
    // Comments and separators do not disturb execution.
    "# leading comment\nputs a ;# trailing\nputs b",
    "puts a; puts b",
    // A loop exit from inside a word still being built. The pops such an exit
    // emits are a run-time effect of a path that leaves, so they must not be
    // charged to the compiler's static depth model — doing so underflowed it.
    "while 1 {incr i; puts [list a [break]]}\nputs done-$i",
    "set n 0\nforeach x {1 2 3} {incr n; puts [list v [continue]]}\nputs n-$n",
    "for {set i 0} {$i<5} {incr i} {puts [string cat x [break]]}\nputs after-$i",
    // A `break` or a `continue` that arrives as a *raised return code* rather
    // than as the direct jump the compiler emits — from a nested script, or
    // from a procedure that returned one. The loop's region absorbs it and must
    // still be there for the next iteration: a region closed by the first one
    // left the second with no loop at all.
    "foreach i {1 2 3} {eval {continue}; puts \"body $i\"}\nputs after",
    "set n 0\nwhile {[incr n] < 4} {eval {continue}; puts no}\nputs n-$n",
    "proc c {} {return -code continue}\nforeach i {1 2 3} {c; puts \"body $i\"}\nputs after",
    "proc b {} {return -code break}\nforeach i {1 2 3} {b; puts \"body $i\"}\nputs after",
    // Nested: the raised code must close the region of the loop it leaves and
    // no other. Closing the outer one instead lost the second outer iteration.
    "foreach j {1 2} {foreach i {1 2 3} {eval {break}}\nputs \"outer $j\"}\nputs after",
    "foreach j {1 2} {foreach i {1 2 3} {eval {continue}}\nputs \"outer $j\"}\nputs after",
    // A `catch` inside the loop absorbs the code first, so the loop's own
    // region is untouched and every iteration still runs.
    "foreach i {1 2 3} {catch {eval {continue}} m; puts \"caught $i\"}\nputs after",
    // `for`'s *step* is not part of the loop as far as `continue` is
    // concerned: `TclCompileForCmd` gives it an exception range with
    // `supportsContinue = 0`, so the code goes outwards to an enclosing loop or
    // leaves as `invoked "continue" outside of a loop`. Sending it back to the
    // step is an infinite loop, which is what these ran into.
    "set n 0\nputs [catch {for {set i 0} {$i < 5} {incr i; continue} {incr n}} m]\nputs $m\nputs \"$i $n\"",
    "set n 0\nputs [catch {for {set i 0} {$i < 5} {incr i; eval continue} {incr n}} m]\nputs $m",
    "proc c2 {} {return -code continue}\nset n 0\nputs [catch {for {set i 0} {$i < 5} {incr i; c2} {incr n}} m opts]\nputs [list $m [dict get $opts -code]]",
    // With an enclosing loop the code is *that* loop's, so the outer body ends
    // where the inner step raised it.
    "set out {}\nfor {set k 0} {$k < 3} {incr k} {set n 0\nfor {set i 0} {$i < 5} {incr i; continue} {incr n}\nlappend out \"$k $i $n\"}\nputs [list $out $k]",
    "set out {}\nforeach k {a b} {set n 0\nfor {set i 0} {$i < 5} {incr i; eval continue} {incr n}\nlappend out $k}\nputs [list $out]",
    "set out {}\nwhile {[llength $out] < 2} {lappend out x\nfor {set i 0} {$i < 5} {incr i; continue} {}}\nputs $out",
    // `break` in the step is still the loop's own, as `for(n)` says, whether it
    // is written there or raised into it.
    "set n 0\nfor {set i 0} {$i < 5} {incr i; break} {incr n}\nputs \"$i $n\"",
    "set n 0\nfor {set i 0} {$i < 5} {incr i; eval break} {incr n}\nputs \"$i $n\"",
    "proc b2 {} {return -code break}\nset n 0\nfor {set i 0} {$i < 5} {incr i; b2} {incr n}\nputs \"$i $n\"",
    // A `continue` in the *body* of the same loop still reaches its step.
    "set n 0\nfor {set i 0} {$i < 5} {incr i} {continue; incr n}\nputs \"$i $n\"",
    "set n 0\nfor {set i 0} {$i < 5} {incr i} {eval continue; incr n}\nputs \"$i $n\"",
    "proc c3 {} {return -code continue}\nset n 0\nfor {set i 0} {$i < 5} {incr i} {c3; incr n}\nputs \"$i $n\"",
    // A `for` with an empty step has no step to shut `continue` off inside.
    "set n 0\nfor {set i 0} {$i < 3} {} {incr i; incr n}\nputs \"$i $n\"",
    // The suite case this was found by: `eval continue` in the step of a `for`
    // nested inside another `for`.
    "puts [apply {{} {\n for {set k 0} {$k < 3} {incr k} {\n set j 0\n list a [ for {set i 0} {$i < 5} {incr i;list a [eval continue]} {\n incr j\n }]\n incr i\n }\n list $i $j $k\n }}]",
    // A loop's *test* is no loop's: `TclCompileWhileCmd` and `TclCompileForCmd`
    // compile it after the exception ranges close, so a `break` or `continue`
    // it raises leaves the loop as a return code. `for {} {[break]} {} {}`
    // ended normally and `for {} {[continue]} {} {}` ran for ever before
    // (`for-6.17`, `for-6.18`).
    "puts [list [catch {for {} {[break]} {} {}} e] $e [catch {while {[break]} {}} e] $e]",
    "puts [list [catch {for {} {[continue]} {} {}} e] $e [catch {while {[continue]} {}} e] $e]",
    "proc t3 {} {for {} {[break]} {} {}}\nproc t4 {} {while {[continue]} {}}\nputs [list [catch t3 e] $e [catch t4 e] $e]",
    // With an enclosing loop the code is that loop's; the inner loop's region
    // must close on the way out, or a later `break` lands back inside it.
    "foreach i {1 2} {while {[break]} {puts in}\nputs after}\nputs done",
    "foreach i {1 2} {while {[continue]} {puts in}\nputs after$i}\nputs done",
    "puts [catch {foreach i {1} {while {[break]} {}}\nputs a\neval break\nputs b}]",
    "puts [list [catch {while 1 {while {[eval break]} {}\nputs inner}} e] $e]",
];

fn tclsh() -> Option<PathBuf> {
    for name in ["tclsh9.0", "tclsh", "tclsh8.6"] {
        let Ok(out) = Command::new("sh")
            .arg("-c")
            .arg(format!("command -v {name}"))
            .output()
        else {
            continue;
        };
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if path.is_empty() {
            continue;
        }
        // Only the exact release this port is written against is an oracle.
        // tclrs targets 9.0.4 (`src/cmd_info.rs`'s `TCL_PATCHLEVEL`), and a
        // reference from any other release reports ITS version's differences
        // as tclrs failures: 8.6 words errors differently ("couldn't compile
        // regular expression" for "cannot compile") and has a different
        // ensemble membership, while 9.0.3 predates the lseq fixes (a zero
        // step yields the empty list where the manual says it yields `count`
        // elements, and a bareword argument is still an expr). The ubuntu CI
        // image ships 8.6, so CI skips these and they run against a matching
        // tclsh locally.
        let Ok(v) = Command::new("sh")
            .arg("-c")
            .arg(format!("printf 'puts [info patchlevel]\\n' | {path}"))
            .output()
        else {
            continue;
        };
        if String::from_utf8_lossy(&v.stdout).trim() == "9.0.4" {
            return Some(PathBuf::from(path));
        }
    }
    None
}

fn reference_output(tclsh: &PathBuf, program: &str) -> String {
    let path = std::env::temp_dir().join(format!("tclrs-exec-{}.tcl", std::process::id()));
    std::fs::write(&path, program).expect("write program");
    let out = Command::new(tclsh).arg(&path).output().expect("run tclsh");
    let _ = std::fs::remove_file(&path);
    assert!(
        out.status.success(),
        "tclsh rejected program:\n{program}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn execution_matches_tclsh() {
    let Some(tclsh) = tclsh() else {
        eprintln!("skipping: no tclsh 9.0.4 on PATH");
        return;
    };

    let mut failures = Vec::new();
    for program in PROGRAMS {
        let expected = reference_output(&tclsh, program);
        match tclrs::eval(program) {
            Ok(outcome) if outcome.output == expected => {}
            Ok(outcome) => failures.push(format!(
                "program:\n{program}\n  tclsh: {expected:?}\n  tclrs: {:?}",
                outcome.output
            )),
            Err(e) => failures.push(format!(
                "program:\n{program}\n  tclsh: {expected:?}\n  tclrs failed: {e}"
            )),
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} programs diverge:\n\n{}",
        failures.len(),
        PROGRAMS.len(),
        failures.join("\n\n")
    );
}

/// A script's value is the value of its last command, which is what command
/// substitution reads.
#[test]
fn script_value_is_the_last_command() {
    assert_eq!(tclrs::eval("set x 7").unwrap().result, "7");
    assert_eq!(tclrs::eval("set x 7\nexpr {$x*2}").unwrap().result, "14");
    assert_eq!(tclrs::eval("").unwrap().result, "");
    assert_eq!(tclrs::eval("while {0} {puts x}").unwrap().result, "");
}

/// Constructs that are not built yet must be rejected at compile time rather
/// than silently doing something else.
#[test]
fn unsupported_constructs_are_refused() {
    for (src, expected) in [
        // `proc`, `foreach`, `set a(1) x`, `uplevel` and `rename` have all
        // stood here in turn, each until the phase that built it landed.
        // `interp create` stands in now: it is a command this frontend has no
        // implementation of at all, which is what this entry is for — an
        // *unknown name*, reported by the dispatcher's own fallthrough, as
        // opposed to a command that exists and refuses something.
        //
        // `rename` was the entry until `src/cmd_namespace.rs` implemented it.
        // It now answers `can't rename "a": command doesn't exist`, which comes
        // from a command that exists, so it stopped measuring what this test
        // measures. `uplevel` before it went the same way, to
        // `src/cmd_scope.rs`; the entry below covers what is left of it.
        //
        // `interp` is chosen because a second interpreter is not on any current
        // branch: `tclrs::Interp` is created by the host, never by a script.
        ("interp create i", "invalid command name \"interp\""),
        // `uplevel` exists now, and used to refuse a level it could not reach —
        // `proc outer {} {inner}` / `proc inner {} {uplevel 1 {set x 1}}` was
        // `"uplevel" to level 1 is not supported` here. It became an answer when
        // the slot-name table landed, and `uplevel 1 {set brandnew 1}` — a *new*
        // variable in the target frame — became one when the published line's
        // frame projection was merged in.
        //
        // `upvar 1 brandnew z` stood here after them, refused because a link is
        // the *address* of one slot and a name the target procedure never wrote
        // had none. A frame grows a slot for such a name now
        // (`cmd_scope::runtime_slot_alloc`), so it answers too, byte-compared
        // against tclsh in `tests/frame_differential.rs`.
        //
        // `array startsearch` stood here after that, refused for want of a
        // cursor kept across commands. The search-token family is built now and
        // byte-compared against tclsh in `tests/array_differential.rs`.
        // This entry was `expr {sin(1)}` until `src/expr_math.rs` landed the
        // whole of `mathfunc(n)`; `sin` is an answer now, so the entry moved
        // to the part of `expr`'s function call that is still not built — a
        // function a *script* defines. tclsh resolves `triple(2)` to the
        // command `tcl::mathfunc::triple`, so a procedure of that name
        // extends `expr`; here only the built-in table is consulted, and the
        // name resolves to nothing. The wording is tclsh's own for a name
        // that answers to no command.
        (
            "proc tcl::mathfunc::triple {x} {expr {3*$x}}\nputs [expr {triple(2)}]",
            "invalid command name \"tcl::mathfunc::triple\"",
        ),
        // A `break` that reaches the outermost level is reported by what it
        // was rather than by the code it carried — the return-code machinery
        // is what raises it, and this is where nothing is left to absorb it.
        ("break", "invoked \"break\" outside of a loop"),
        ("continue", "invoked \"continue\" outside of a loop"),
        ("return -code error zap", "zap"),
    ] {
        let err = tclrs::eval(src).expect_err(&format!("{src:?} should fail"));
        assert!(
            err.contains(expected),
            "{src:?}: expected an error mentioning {expected:?}, got {err:?}"
        );
    }
}

/// Integer overflow promotes rather than wrapping — Tcl 9's integers are
/// arbitrary precision, and this used to be the error that stood in for one.
#[test]
fn integer_overflow_promotes_rather_than_wrapping() {
    let outcome = tclrs::eval("puts [expr {9223372036854775807 + 1}]").expect("promotes");
    assert_eq!(outcome.output, "9223372036854775808\n");
    // Wrapping would have printed `-9223372036854775808`, which is the answer
    // this test existed to forbid; it is still forbidden, now by the value
    // rather than by an error.
    let outcome = tclrs::eval("puts [expr {-9223372036854775807 - 2}]").expect("promotes");
    assert_eq!(outcome.output, "-9223372036854775809\n");
}

/// `i64::MIN % -1` and `i64::MIN / -1` are the two integer operations whose
/// hardware form traps. Tcl answers 0 and a bignum, and so must this: the
/// process must not abort either way. Found by the conformance run against the
/// official suite.
#[test]
fn min_int_over_negative_one_does_not_trap() {
    let min = "set min [expr {-9223372036854775807 - 1}]\n";
    let outcome = tclrs::eval(&format!("{min}puts [expr {{$min % -1}}]")).expect("remainder");
    assert_eq!(outcome.output, "0\n", "tclsh prints 0 for this remainder");

    let outcome = tclrs::eval(&format!("{min}puts [expr {{$min / -1}}]")).expect("quotient");
    assert_eq!(
        outcome.output, "9223372036854775808\n",
        "the quotient is one past `i64::MAX`, which is a bignum and not an error"
    );
}

/// A script is evaluated one command at a time, so a syntax error partway
/// through does not unwrite the commands before it.
///
/// `Tcl_EvalEx` parses ONE command, runs it, and only then parses the next.
/// tclrs lowers a whole script to one chunk, which is what makes it fast — and
/// what used to make `puts hi` followed by `puts {` print nothing at all before
/// reporting `missing close-brace`, where tclsh prints `hi` first. The same
/// ordering decides WHICH error is reported: a command that fails at run time
/// before the malformed text is reached is the failure tclsh names, not the
/// syntax error further down.
///
/// Both engines run the same file and both halves are compared — stdout and
/// exit status — so neither expectation is written from memory. tclrs does not
/// print the reference's `while executing "..."` command stack (see
/// `run_source` in `src/main.rs`), so only stdout and the status are compared.
#[test]
fn a_syntax_error_does_not_unwrite_the_commands_before_it() {
    let Some(tclsh) = tclsh() else {
        eprintln!("skipping: no tclsh 9.0.4 on PATH");
        return;
    };
    let tclrs_bin = env!("CARGO_BIN_EXE_tclrs");

    // (name, program) — each ends in a command the parser cannot complete.
    let cases: &[(&str, &str)] = &[
        // Output written before the bad command survives.
        ("unterminated brace", "puts hi\nputs {\n"),
        ("unterminated quote", "puts one\nputs two\nputs \"\n"),
        ("unterminated bracket", "puts a\nputs [set\n"),
        // A run-time failure BEFORE the syntax error is the error reported:
        // tclsh never reaches the malformed command.
        ("run-time error wins", "puts hi\nstring\nputs {\n"),
        ("unset variable wins", "puts hi\nputs $nope\nputs {\n"),
        // Nothing ran before it, so the syntax error is all there is.
        ("bad first command", "puts {\n"),
    ];

    let dir = std::env::temp_dir();
    let mut failures = Vec::new();
    for (i, (name, program)) in cases.iter().enumerate() {
        let path = dir.join(format!("tclrs-incremental-{}-{i}.tcl", std::process::id()));
        std::fs::write(&path, program).expect("write program");
        let want = Command::new(&tclsh).arg(&path).output().expect("run tclsh");
        let got = Command::new(tclrs_bin)
            .arg(&path)
            .output()
            .expect("run tclrs");
        let _ = std::fs::remove_file(&path);

        if want.stdout != got.stdout || want.status.code() != got.status.code() {
            failures.push(format!(
                "{name}:\n{program}  tclsh: status {:?} stdout {:?}\n  tclrs: status {:?} stdout {:?}",
                want.status.code(),
                String::from_utf8_lossy(&want.stdout),
                got.status.code(),
                String::from_utf8_lossy(&got.stdout),
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// The location a syntax error names is the line the FAILING COMMAND starts on,
/// not the line the scan ran out of text on. `puts hi` on line 1 and `puts {`
/// on line 2 of a three-line file is `line 2` in tclsh; tclrs reported `line 3`,
/// the end of the text the open brace swallowed.
#[test]
fn a_syntax_error_is_located_at_the_command_that_failed() {
    let Some(tclsh) = tclsh() else {
        eprintln!("skipping: no tclsh 9.0.4 on PATH");
        return;
    };
    let path = std::env::temp_dir().join(format!("tclrs-locate-{}.tcl", std::process::id()));
    std::fs::write(&path, "puts hi\nputs {\n").expect("write program");

    let want = Command::new(&tclsh).arg(&path).output().expect("run tclsh");
    let got = Command::new(env!("CARGO_BIN_EXE_tclrs"))
        .arg(&path)
        .output()
        .expect("run tclrs");
    let _ = std::fs::remove_file(&path);

    let want = String::from_utf8_lossy(&want.stderr).into_owned();
    let got = String::from_utf8_lossy(&got.stderr).into_owned();
    let line_of = |s: &str| {
        s.lines().find_map(|l| {
            l.trim()
                .strip_prefix("(file ")?
                .rsplit_once("line ")
                .map(|(_, n)| n.trim_end_matches(')').to_string())
        })
    };
    assert_eq!(
        line_of(&got),
        line_of(&want),
        "tclsh stderr:\n{want}\ntclrs stderr:\n{got}"
    );
}

/// A failure inside a PROCEDURE body carries no `(file … line N)` line, because
/// the line it would carry is not the one tclsh names.
///
/// tclsh's `(file …)` always names the top-level command that was running,
/// which for a failure inside a procedure is the CALL. The line a call op
/// carries inside a body is the body's own: a three-line procedure called from
/// line 10 reported `line 3` here, where tclsh reports `(procedure "p" line 3)`
/// for that position and `(file … line 10)` for the file. Printing the body's
/// line under a `(file …)` label is a wrong answer; printing none is the
/// documented one, and is what every other run-time failure inside a procedure
/// already did (`error`, a division by zero, an unset variable).
///
/// What this must NOT do is stop locating a top-level failure, so both halves
/// are checked: tclsh's own location line is compared verbatim where tclrs
/// prints one, and tclrs must print one for every top-level case here.
#[test]
fn a_failure_inside_a_procedure_is_not_given_the_bodys_line() {
    let Some(tclsh) = tclsh() else {
        eprintln!("skipping: no tclsh 9.0.4 on PATH");
        return;
    };
    let tclrs_bin = env!("CARGO_BIN_EXE_tclrs");
    let dir = std::env::temp_dir();

    let located = |text: &str| -> Option<String> {
        text.lines()
            .find(|l| l.trim_start().starts_with("(file "))
            .map(|l| l.trim().to_string())
    };
    let run = |bin: &std::ffi::OsStr, path: &std::path::Path| -> String {
        let out = Command::new(bin).arg(path).output().expect("run");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };

    // Inside a procedure, reached through each construct that can call one.
    let unlocated: &[&str] = &[
        "proc p {} { nosuch }\np\n",
        "proc p {} { nosuch }\nforeach x 1 { p }\n",
        "proc p {} { nosuch }\nswitch -exact b { default { p } }\n",
        "proc p {} { nosuch }\nif {1} { p }\n",
        "puts one\nproc p {} {\n    puts x\n    nosuch\n}\np\n",
    ];
    // At the top level, where the compiler DOES know the file line.
    let located_cases: &[&str] = &[
        "nosuchcommand\n",
        "string\n",
        "puts one\nputs \"unterminated\n",
        "puts one\nset x [expr {1 +}]\n",
        "puts hi\nputs {\n",
    ];

    let mut failures = Vec::new();
    for (i, program) in unlocated.iter().chain(located_cases).enumerate() {
        let top = i >= unlocated.len();
        let path = dir.join(format!("tclrs-procloc-{}-{i}.tcl", std::process::id()));
        std::fs::write(&path, program).expect("write program");
        let want = run(tclsh.as_os_str(), &path);
        let got = run(std::ffi::OsStr::new(tclrs_bin), &path);
        let _ = std::fs::remove_file(&path);

        match (top, located(&got)) {
            // A top-level failure must still be located, and located the way
            // tclsh locates it.
            (true, Some(line)) if want.contains(&line) => {}
            (true, other) => failures.push(format!(
                "top level:\n{program}  tclsh:\n{want}  tclrs located: {other:?}"
            )),
            // Inside a procedure, tclrs prints no location at all.
            (false, None) => {}
            (false, Some(line)) => failures.push(format!(
                "in a procedure:\n{program}  tclsh:\n{want}  tclrs located: {line}"
            )),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// A command substitution INSIDE AN EXPRESSION must not move the line a failure
/// is reported at.
///
/// `if`, `while` and `expr` take an expression, and `expr.rs` re-parses that
/// text: `parser::command_at` and `parser::quoted_at` each start a fresh parser
/// at `line: 1`, so a `[…]` inside the expression carries lines numbered from
/// the expression rather than from the script. That is the same relative
/// numbering a re-parsed body carries, and `Compiler::body_depth` is what keeps
/// it out of `Compiler::command_line` — but only bodies were bumping it, so
/// `if {[llength $x]} {p12 1}` on line 2 reported `(file … line 1)` where tclsh
/// reports line 2. The fuzzer found it seven times at seed 70123, minimising to
/// three distinct cases that were all this.
///
/// A word-level substitution (`puts [p12 1]`) is not affected either way — it
/// comes from the script's own parse and already carries the absolute line —
/// so it is checked here too, to pin that the fix changed nothing for it.
#[test]
fn a_substitution_in_an_expression_keeps_the_scripts_line() {
    let Some(tclsh) = tclsh() else {
        eprintln!("skipping: no tclsh 9.0.4 on PATH");
        return;
    };
    let tclrs_bin = env!("CARGO_BIN_EXE_tclrs");
    let dir = std::env::temp_dir();

    let located = |text: &str| -> Option<String> {
        text.lines()
            .find(|l| l.trim_start().starts_with("(file "))
            .map(|l| {
                let l = l.trim();
                // The path differs between the two runs only in nothing — both
                // are given the same file — but keep just the line to make a
                // mismatch read as the number it is.
                l.rsplit_once("line ")
                    .map(|(_, n)| n.trim_end_matches(')').to_string())
                    .unwrap_or_else(|| l.to_string())
            })
    };
    let run = |bin: &std::ffi::OsStr, path: &std::path::Path| -> String {
        let out = Command::new(bin).arg(path).output().expect("run");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };

    // Each fails on a line after the first, so a reset to 1 is visible.
    let programs: &[&str] = &[
        // The reduced form of all three minimised fuzz findings.
        "set x 1\nif {[llength $x]} {nosuchcommand}\n",
        "set x 1\nset y 2\nif {[llength $x]} {nosuchcommand}\n",
        // The condition's substitution nested one deeper.
        "set x 1\nif {[expr {[llength $x]}]} {nosuchcommand}\n",
        // `while` and `expr` take the same expression path.
        "set x 1\nset w 0\nwhile {[llength $x] && $w < 2} {incr w; nosuchcommand}\n",
        "set x 1\nputs [expr {[llength $x]}]\nnosuchcommand\n",
        // A quoted operand is re-parsed by `quoted_at`, the same way.
        "set x 1\nif {\"[llength $x]\" eq \"1\"} {nosuchcommand}\n",
        // An expression error raised from inside the body, not a call.
        "set s2 {a b c}\nif {[llength $s2]} {if {\"b\" in \u{f8}x} {}}\n",
        // Word-level substitution: unchanged by the fix, pinned here.
        "set x 1\nputs [nosuchcommand]\n",
        "set x 1\nset y 2\nputs [nosuchcommand]\n",
    ];

    let mut failures = Vec::new();
    for (i, program) in programs.iter().enumerate() {
        let path = dir.join(format!("tclrs-exprloc-{}-{i}.tcl", std::process::id()));
        std::fs::write(&path, program).expect("write program");
        let want = run(tclsh.as_os_str(), &path);
        let got = run(std::ffi::OsStr::new(tclrs_bin), &path);
        let _ = std::fs::remove_file(&path);

        if located(&got) != located(&want) {
            failures.push(format!(
                "{program}  tclsh line: {:?}\n  tclrs line: {:?}\n  tclsh stderr:\n{want}",
                located(&want),
                located(&got),
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
