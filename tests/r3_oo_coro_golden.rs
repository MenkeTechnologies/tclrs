//! Object copies and the result codes of coroutines.

mod golden;

use golden::ok;

#[test]
fn pinned() {
    golden::check(
        "r3_oo_coro_golden",
        &[
            ok("a_copied_object_keeps_its_variables_under_a_filter", "oo::class create A {variable n; constructor {x} {set n $x}; method get {} {return $n}; filter flt; method flt args {puts \"flt [lindex [self target] 1]\"; next {*}$args}}\nA create bob 3\noo::copy bob rob; puts [rob get]\n", "flt <cloned>\nflt get\n3\n"),
            ok("a_code_leaves_a_coroutine_of_the_outermost_script", "proc c2 {} {yield; return -code break}; coroutine cc c2; puts [catch {foreach x {1 2} {cc; puts $x}} m]$m\nproc c3 {} {yield; return -code continue x}; coroutine cc c3; puts [catch cc m o]$m,[dict get $o -errorcode]\nproc c4 {} {yield; return -code 5 x}; coroutine cc c4; puts [catch cc m o]$m,[dict get $o -errorcode]\nproc c5 {} {yield; return -level 2 x}; coroutine cc c5; puts [catch cc m]$m\nproc c6 {} {yield; return -code return x}; coroutine cc c6; proc w {} {cc; return after}; puts [w]\nproc c8 {} {yield; return -code break z}\nproc mk {} {coroutine cc c8; foreach x {1 2} {cc; puts $x}; return ok}; puts [mk]\nif 1 {coroutine cc c8}; foreach x {1 2} {cc; puts $x}; puts done\n", "1invoked \"break\" outside of a loop\n1invoked \"continue\" outside of a loop,TCL UNEXPECTED_RESULT_CODE 4\n1command returned bad code: 5,TCL UNEXPECTED_RESULT_CODE 5\n0x\nafter\nok\ndone\n"),
            ok("a_code_leaves_a_coroutine_created_in_a_substitution", "proc prod {n} {yield [info coroutine]; for {set i 0} {$i<$n} {incr i} {yield $i}; return -code break}\nset p [coroutine gp prod 2]; while 1 {puts [$p]}; puts over\ncoroutine gq prod 2; puts [catch {while 1 {puts [gq]}} m]$m\n", "0\n1\nover\n0\n1\n1invoked \"break\" outside of a loop\n"),
        ],
    );
}
