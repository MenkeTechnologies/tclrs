//! Functions of `expr` as the `tcl::mathfunc` commands they are.

mod golden;

use golden::ok;

#[test]
fn pinned() {
    golden::check(
        "mathfunc_golden",
        &[
            ok("a_builtin_function_is_replaced", "puts [expr {abs(-2)}]\nproc tcl::mathfunc::abs x {return \"abs of $x\"}\nputs [expr {abs(-2)}]\nputs [eval {expr {abs(3)}}]\nrename tcl::mathfunc::abs {}\nputs [catch {expr {abs(-2)}} m],$m\n", "2\nabs of -2\nabs of 3\n1,invalid command name \"tcl::mathfunc::abs\"\n"),
            ok("a_namespace_has_functions_of_its_own", "namespace eval n::tcl::mathfunc {proc half x {expr {$x / 2.0}}}\nnamespace eval n {proc f x {expr {half($x) + sqrt(4)}}; puts [expr {half(3)}]}\nputs [n::f 5]\nputs [catch {expr {half(1)}} m],$m\n", "1.5\n4.5\n1,invalid command name \"tcl::mathfunc::half\"\n"),
            ok("a_procedure_extends_expr", "proc early x {expr {dbl($x) + 1}}\nputs [catch {expr {dbl(3)}} m],$m\nproc tcl::mathfunc::dbl {x} {expr {$x*2}}\nputs [expr {dbl(3)}],[early 4]\nproc ::tcl::mathfunc::avg args {expr {[::tcl::mathop::+ {*}$args]/double([llength $args])}}\nputs [expr {avg(1,2,3)}],[expr {dbl(avg(1,2))+1}],[expr {max(1,dbl(2))}]\nproc f {} {set k 4; set s 0; foreach i {1 2} {incr s [expr {dbl($k) + $i}]}; eval {expr {dbl($s)}}}\nputs [f]\nputs [catch {expr {nosuch(1)}} m],$m\nputs [catch {expr {dbl(1,2)}} m],$m\nif {dbl(0)} {puts no} else {puts zero}\n", "1,invalid command name \"tcl::mathfunc::dbl\"\n6,9\n2.0,4.0,4\n38\n1,invalid command name \"tcl::mathfunc::nosuch\"\n1,wrong # args: should be \"tcl::mathfunc::dbl x\"\nzero\n"),
            ok("functions_are_commands", "puts [tcl::mathfunc::sqrt 16],[::tcl::mathfunc::max 1 5 3]\nset f ::tcl::mathfunc::int\nputs [$f 3.7],[lmap x {1.2 2.7} {tcl::mathfunc::round $x}]\nputs [catch {tcl::mathfunc::sqrt} m],$m\nputs [catch {tcl::mathfunc::abs x} m],$m\nproc tcl::mathfunc::dbl x {expr {$x * 2}}\nputs [lsort [info functions d*]],[info functions nope]\n", "4.0,5\n3,1 3\n1,not enough arguments for math function \"sqrt\"\n1,expected number but got \"x\"\ndbl double,\n"),
            ok("a_procedures_result_is_read_as_expr_reads_an_operand", "proc tcl::mathfunc::hex {} {return \" 0x10\"}\nproc tcl::mathfunc::yes {} {return yes}\nproc tcl::mathfunc::sin x {return 0x20}\nputs <[expr {hex()}]>,<[expr {1 ? hex() : 0}]>,<[expr {sin(1)}]>,<[expr {yes()}]>\nputs [expr {yes() ? \"on\" : \"off\"}],[expr {!yes()}],[expr {yes() && 1}]\nif {yes()} {puts taken}\n", "<16>,<16>,<32>,<yes>\non,0,1\ntaken\n"),
            ok("abs_keeps_the_text_it_was_given", "puts <[tcl::mathfunc::abs { 0x0}]>,<[tcl::mathfunc::abs 1e-324]>,<[::tcl::mathfunc::abs { 5}]>\nputs <[tcl::mathfunc::abs -0]>,<[tcl::mathfunc::abs -0x10]>,<[tcl::mathfunc::abs -0.0]>,<[tcl::mathfunc::abs 1_0]>\nputs <[expr {abs(\" 0x10\")}]>,<[expr {abs(\"1e-324\")}]>,<[expr {abs(\" 5\") + 1}]>\n", "< 0x0>,<1e-324>,< 5>\n<0>,<16>,<0.0>,<1_0>\n<16>,<0.0>,<6>\n"),
        ],
    );
}
