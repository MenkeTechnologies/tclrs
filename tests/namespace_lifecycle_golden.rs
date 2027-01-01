//! Namespaces deleted, entered from a procedure, and procedures moved between them.

mod golden;

use golden::ok;

#[test]
fn pinned() {
    golden::check(
        "namespace_lifecycle_golden",
        &[
            ok("a_deleted_namespace_takes_its_commands_and_variables", "namespace eval a {variable x 1; proc p {} {return 1}; namespace eval b {proc q {} {return 2}; variable y 3}}\nputs [a::p][a::b::q]\nset n a; namespace delete $n\nputs [catch {a::p} m]$m; puts [catch {a::b::q} m]$m\nputs [info exists a::x][catch {set a::b::y} m]$m\nnamespace eval a {}\nputs [info commands a::*][info vars a::*]; puts [catch {a::p} m]$m\n", "12\n1invalid command name \"a::p\"\n1invalid command name \"a::b::q\"\n01can't read \"a::b::y\": no such variable\n\n1invalid command name \"a::p\"\n"),
            ok("a_namespace_deleted_by_a_procedure", "namespace eval a {proc p {} {return 1}}\nproc t {} {namespace delete ::a; a::p}\nputs [a::p]; puts [catch t m]$m\nnamespace eval b {proc sub {} {namespace delete [namespace current]; return still}}\nputs [b::sub]; puts [namespace exists b]; puts [catch {b::sub} m]$m\nnamespace eval im {proc z {} {return z}; namespace export z}; namespace import im::z\nputs [z]; namespace delete im; puts [catch z]\nnamespace eval t {variable v 2}\ntrace add variable ::t::v unset {apply {args {puts \"unset $args\"}}}\nnamespace delete t\n", "1\n1invalid command name \"a::p\"\nstill\n0\n1invalid command name \"b::sub\"\nz\n1\nunset ::t::v {} unset\n"),
            ok("a_computed_rename_reaches_every_call", "proc p {} {return 1}; proc q {} {return 2}\nset a p; set b r; rename $a $b\nputs [catch p m]$m; puts [r]; rename $b {}; puts [catch r m]$m\nforeach f {q} {rename $f {}}; puts [catch q m]$m\n", "1invalid command name \"p\"\n1\n1invalid command name \"r\"\n1invalid command name \"q\"\n"),
            ok("info_vars_in_a_namespace", "namespace eval z {variable v 1 w 2; variable u; puts [lsort [info vars]]; puts [lsort [info vars v*]]; puts [info vars nosuch]}\nputs [lsort [info vars z::*]]; puts [lsort [info vars ::z::*]]\nnamespace eval z {puts [lsort [info vars ::z::v]]; puts [llength [info vars tcl_pl*]]}\nset gg 1; namespace eval z {puts [info vars g*]; puts [info exists gg]; puts [info globals gg]; puts [catch {puts $gg} m]$m}\nproc z::pp {} {variable v; set loc 1; return [lsort [info vars]][lsort [info locals]]}; puts [z::pp]\n", "u v w\nv\n\n::z::u ::z::v ::z::w\n::z::u ::z::v ::z::w\n::z::v\n0\n\n0\ngg\n1can't read \"gg\": no such variable\nloc vloc\n"),
            ok("a_procedure_renamed_into_a_namespace_runs_there", "namespace eval a {variable v A; proc p {x {y 2} args} {variable v; return \"$x $y $args $v [namespace current] [h]\"}; proc h {} {return ha}}\nnamespace eval b {variable v B; proc h {} {return hb}}\nrename a::p b::pp; puts [b::pp 1]\nputs [info args b::pp]; puts [info default b::pp y d]$d; puts [catch b::pp m]$m\nproc a::p {} {return again}; puts [a::p]\nrename b::pp ::gp; puts [catch {gp 1} m]$m\n", "1 2  B ::b hb\nx y args\n12\n1wrong # args: should be \"b::pp x ?y? ?arg ...?\"\nagain\n1can't read \"v\": no such variable\n"),
            ok("namespace_eval_in_a_procedure", "proc f {} {set x loc; namespace eval foo {set x 1; proc g {} {return G}; variable y 2}; return $x[foo::g]}\nputs [f]$foo::x$foo::y\nproc h n {namespace eval $n {variable z 9; puts [namespace current],[info level],[uplevel 1 {set n}]}; set ${n}::z}\nputs [h bar]\nproc e {} {\n  namespace eval q {\n     error boo\n  }\n}\ncatch e; puts $errorInfo\nproc mk {ns body} {namespace eval $ns $body}\nmk zed {proc hi {} {return hi[namespace current]}}; puts [zed::hi]\n", "locG12\n::bar,2,bar\n9\nboo\n    while executing\n\"error boo\"\n    (in namespace eval \"::q\" script line 2)\n    invoked from within\n\"namespace eval q {\n     error boo\n  }\"\n    (procedure \"e\" line 2)\n    invoked from within\n\"e\"\nhi::zed\n"),
        ],
    );
}
