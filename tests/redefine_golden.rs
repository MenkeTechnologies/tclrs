//! Procedures defined twice, and built-in commands replaced or renamed.

mod golden;

use golden::ok;

#[test]
fn pinned() {
    golden::check(
        "redefine_golden",
        &[
            ok("a_builtin_is_replaced", "puts [string length [clock seconds]]\nproc clock args {return \"fake $args\"}\nputs [clock seconds]\nproc uses {} {set t [clock seconds]; eval {append t !}}\nputs [uses]\nputs [eval {clock seconds}]\nproc lreverse l {return \"rev $l\"}\nputs [lreverse {1 2}]\nrename incr old_incr\nproc incr {v {n 1}} {upvar 1 $v x; old_incr x [expr {$n * 10}]}\nset i 1; incr i; incr i 2\nputs $i\nproc loop {} {set k 0; while {$k < 30} {incr k}; return $k}\nputs [loop]\nrename if when\nproc t {x} {when {$x} {return yes} else {return no}}\nputs [t 1][t 0]\n", "10\nfake seconds\nfake seconds!\nfake seconds\nrev 1 2\n31\n30\nyesno\n"),
            ok("a_builtin_is_wrapped_and_restored", "rename puts _puts\nproc puts args {_puts \"\\[log\\] [lindex $args end]\"}\nputs hello\nproc g {} {puts \"from g\"}\ng\neval {puts nested}\nnamespace eval n {puts inner; proc h {} {_puts plain}; h}\n_puts [info commands *puts]\nrename puts {}\n_puts [catch {puts gone} m],$m\n_puts [catch {eval {puts gone}} m],$m\nrename _puts puts\nputs back\ng\nputs [catch {_puts x} m],$m\nputs [catch {rename puts set} m],$m\n", "[log] hello\n[log] from g\n[log] nested\n[log] inner\nplain\n_puts puts\n1,invalid command name \"puts\"\n1,invalid command name \"puts\"\nback\nfrom g\n1,invalid command name \"_puts\"\n1,can't rename to \"set\": command already exists\n"),
            ok("a_procedure_is_redefined", "proc foo {} {return 1}\nputs [foo]\nproc foo {} {return 2}\nputs [foo]\nproc user {x} {foo $x}\nproc foo {a {b 2}} {list $a $b}\nputs [user 3]\nputs [info args foo],[info body foo]\nputs [catch {foo} m],$m\nnamespace eval n {\n  proc p {} {return old}\n  puts [p]\n  proc p {} {return new}\n  proc q {} {p}\n}\nproc n::p {} {return newest}\nputs [n::p],[n::q],[::n::p]\n", "1\n2\n3 2\na b,list $a $b\n1,wrong # args: should be \"foo a ?b?\"\nold\nnewest,newest,newest\n"),
            ok("a_procedure_is_wrapped", "proc foo {x} {return \"orig $x\"}\nrename foo _foo\nproc foo {x} {return \"wrapped [_foo $x]\"}\nputs [foo 1]\nproc bar {} {foo 2}\nputs [bar]\nrename foo {}\nputs [catch {foo 1} m],$m\nrename _foo foo\nputs [bar]\nputs [catch {_foo 1} m],$m\n", "wrapped orig 1\nwrapped orig 2\n1,invalid command name \"foo\"\norig 2\n1,invalid command name \"_foo\"\n"),
            ok("a_tailcall_resolves_in_its_namespace", "proc a {} {return global}\nnamespace eval n {\n  proc a {} {return inner}\n  proc b {} {tailcall a}\n  proc c {} {tailcall ::a}\n}\nputs [n::b],[n::c]\n", "inner,global\n"),
            ok("a_computed_command_returns_from_its_procedure", "proc t {x} {{*}{if {$x} {return yes} else {return no}}; return fell}\nputs [catch {t 1} m],$m\nputs [t 0]\nproc loop {} {set c break; set n 0; while 1 {incr n; if {$n == 3} $c; if {$n > 9} break}; return $n}\nputs [loop]\nproc w {cmd} {foreach x {1 2 3} {{*}$cmd {if {$x == 2} {break}}; lappend r $x}; return $r}\nputs [w {if 1}]\nproc e {} {{*}{if 1 {error boom info {A B}}}}\nputs [catch e m o],$m,[dict get $o -errorcode]\n", "0,yes\nno\n3\n1\n1,boom,A B\n"),
            ok("a_builtin_is_replaced_by_its_absolute_name", "rename puts out\nproc ::puts {args} {return \"redef $args\"}\nout [puts a b]\nout [::puts c]\n", "redef a b\nredef c\n"),
            ok("a_call_before_the_rename_ran_is_refused_after_it", "proc f {} {return body}\nproc g {} {f}\nputs [g]\nrename f h\nputs [catch g m],$m\nputs [h]\n", "body\n1,invalid command name \"f\"\nbody\n"),
            ok("commands_the_compiler_lowers_are_replaced", "if {1} {proc set {a b} {return \"$a is $b\"}}\nputs [set x 1]\nputs <[proc while {a b} {return \"while $a $b\"}]>\nputs [while 0 {puts never}]\nproc yield {} {return yielded}\nputs [yield]\nproc coroutine {a b} {list $a $b}\nputs [coroutine c g]\nproc f {} {}\nproc f {} {return second}\nputs [f]\n", "x is 1\n<>\nwhile 0 puts never\nyielded\nc g\nsecond\n"),
        ],
    );
}
