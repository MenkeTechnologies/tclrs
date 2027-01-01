//! Coroutines of every kind of command, against answers recorded from the reference interpreter.

mod golden;

use golden::{failing, ok};

#[test]
fn pinned() {
    golden::check(
        "coroutine_golden",
        &[
            ok(
                "generators",
                "proc gen {n} { for {set i 0} {$i<$n} {incr i} {yield $i}; return end }\nforeach n {a b} { coroutine gen_$n gen 2 }\nputs [gen_a]; puts [gen_b]\n",
                "1\n1\n",
            ),
            failing(
                "created_and_fails",
                "proc f {} {error x}; coroutine c f\n",
                "",
                "x\n    while executing\n\"error x\"\n    (procedure \"f\" line 1)\n    invoked from within\n\"f\"\n    invoked from within\n\"coroutine c f\"\n    (file \"created_and_fails.tcl\" line 1)\n",
                1,
            ),
            failing(
                "resumed_and_fails",
                "proc f {} {yield; error x}; coroutine c f; c\n",
                "",
                "x\n    while executing\n\"error x\"\n    (procedure \"f\" line 1)\n    invoked from within\n\"f\"\n    invoked from within\n\"c\"\n    (file \"resumed_and_fails.tcl\" line 1)\n",
                1,
            ),
            ok(
                "error_from_a_procedure",
                "proc f {} {yield; error x}\nproc g {} {c}\ncoroutine c f; puts [catch g m o]; puts $o\n",
                "1\n-code 1 -level 0 -errorstack {INNER {returnImm x {}} CALL f CALL g} -errorcode NONE -errorinfo {x\n    while executing\n\"error x\"\n    (procedure \"f\" line 1)\n    invoked from within\n\"f\"\n    invoked from within\n\"c\"\n    (procedure \"g\" line 1)\n    invoked from within\n\"g\"} -errorline 1\n",
            ),
            ok(
                "frames",
                "proc f {} {yield [info level]; yield [info level 0]; upvar 1 q r; set r 5; yield [uplevel 1 {set r2 9; info level}]; yield [info commands c]; rename c d; yield [info coroutine]}\nproc g {} {set q 1; puts [coroutine c f]; puts [c]; puts [c]; puts $q; puts [c]; c;  d}\ng; puts $q; puts $r2\n",
                "1\nf\n0\n1\nc\n5\n9\n",
            ),
            ok(
                "return_code",
                "proc f {} {yield 1; puts here; return -code error foo}\ncoroutine c f; catch c m o; puts $m; puts [dict get $o -errorinfo]; puts [catch c m]; puts $m\n",
                "here\nfoo\nfoo\n    while executing\n\"f\"\n    invoked from within\n\"c\"\n1\ninvalid command name \"c\"\n",
            ),
            ok(
                "deleted_in_try",
                "proc f {} {try {yield 1} finally {puts fin}; puts no}\ncoroutine c f; rename c {}; puts done\n",
                "done\n",
            ),
            ok(
                "resume_while_running",
                "proc f {} {c}; proc g {} {yield; c}; coroutine c g; puts [catch c m]; puts $m; puts $::errorInfo\n",
                "1\ncoroutine \"c\" is already running\ncoroutine \"c\" is already running\n    while executing\n\"c\"\n    (procedure \"g\" line 1)\n    invoked from within\n\"g\"\n    invoked from within\n\"c\"\n",
            ),
            ok(
                "namespace_command",
                "namespace eval n {proc f {} {yield [namespace current]; yield [info coroutine]}; coroutine c f; puts [c]; puts [info commands c]; puts [namespace which c]}\nputs [info commands n::c]; namespace delete n; puts [info commands n::c]\n",
                "::n::c\nc\n::n::c\n::n::c\n\n",
            ),
            ok(
                "eval_body",
                "coroutine c eval {yield 1; yield 2; set x 3}; puts [c]; puts [c]; puts $x\n",
                "2\n3\n3\n",
            ),
            ok(
                "yieldto_procedure",
                "proc f {} {set r [yieldto g2 a b]; puts \"r=$r\"; return z}\nproc g2 {x y} {return \"$x-$y [info coroutine]|[info level]\"}\nputs [coroutine c f]; puts [c 1 2 3]\n",
                "a-b |1\nr=1 2 3\nz\n",
            ),
            ok(
                "sleeping_tasks",
                "proc sleep ms {after $ms [info coroutine]; yield}\nproc m n {for {set i 0} {$i<2} {incr i} {puts \"$n $i\"; sleep 20}; incr ::done}\nset done 0\ncoroutine a m A; coroutine b m B; while {$::done<2} {vwait ::done}\n",
                "A 0\nB 0\nA 1\nB 1\n",
            ),
            ok(
                "foreach_in_body",
                "proc f {} {foreach x {1 2 3} {yield $x}}\nproc all {c} {set r {}; while {[llength [info commands $c]]} {lappend r [$c]}; return $r}\ncoroutine c f; puts [all c]\n",
                "2 3 {}\n",
            ),
            failing(
                "exit_in_body",
                "proc f {} {yield 1; exit 3}; coroutine c f; c; puts no\n",
                "",
                "",
                3,
            ),
            ok(
                "inject_and_probe",
                "puts [catch {coroprobe x} m]; puts $m; puts [catch {coroinject} m]; puts $m; proc f {} {yield 1}; puts [catch {coroprobe f x} m]; puts $m;coroutine c f; puts [catch {coroprobe c x} m]; puts $m; puts [catch {coroprobe c error x} m]; puts $m; coroinject c error zz; puts [catch {c} m]; puts $m; puts $::errorInfo\n",
                "1\nwrong # args: should be \"coroprobe coroName cmd ?arg1 arg2 ...?\"\n1\nwrong # args: should be \"coroinject coroName cmd ?arg1 arg2 ...?\"\n1\ncan only inject a probe command into a coroutine\n1\ninvalid command name \"x\"\n1\nx\n1\nzz\nyield\n    invoked from within\n\"yield 1\"\n    (procedure \"f\" line 1)\n    invoked from within\n\"f\"\n    invoked from within\n\"c\"\n",
            ),
            ok(
                "recursion",
                "proc f n {if {$n} {yield $n; f [expr {$n-1}]}; return x}; coroutine c f 3; while {[info commands c] ne \"\"} {puts [c]}\n",
                "2\n1\nx\n",
            ),
            ok(
                "method_body",
                "oo::class create G { variable i; constructor {} {set i 0}; method run {n} { while {$i<$n} { yield [incr i] }; return done }; method start {} { coroutine [self]::c my run 3 } }\nset g [G new]; puts [$g start]; puts [${g}::c]; puts [${g}::c]; puts [${g}::c]; puts [catch {${g}::c} m]; $g destroy\n",
                "1\n2\n3\ndone\n1\n",
            ),
            ok(
                "lambda_body",
                "coroutine c apply {{n} {while {$n>0} {yield $n; incr n -1}; return fin}} 3\nputs [c]; puts [c]; puts [c]; puts [catch c m]; puts $m\n",
                "2\n1\nfin\n1\ninvalid command name \"c\"\n",
            ),
            ok(
                "nested_scripts",
                "proc p {} {yield a; eval {yield b}; uplevel #0 {yield c}; apply {{} {yield d}}; set l {}; foreach x [lmap y {1 2} {yield $y}] {lappend l $x}; try {yield [join $l ,]} on ok v {return <$v>}}\nputs [coroutine k p]; puts [k]; puts [k]; puts [k]; puts [k]; puts [k X]; puts [k Y]; puts [k Z]\n",
                "a\nb\nc\nd\n1\n2\nX,Y\n<Z>\n",
            ),
            ok(
                "yieldto_error",
                "proc f {} {yieldto return -level 0 -code error bad; return ok}\nputs [catch {coroutine c f} m]; puts $m; puts [c]\n",
                "1\nbad\nok\n",
            ),
            ok(
                "many_coroutines",
                "proc f {} {while 1 {yield [incr ::n]}}\nfor {set i 0} {$i<2000} {incr i} {coroutine c$i f}; puts $n; for {set i 0} {$i<2000} {incr i} {c$i}; puts $n; for {set i 0} {$i<2000} {incr i} {rename c$i {}}; puts [info commands c1*]\n",
                "2000\n4000\n\n",
            ),
            ok(
                "unfinished",
                "proc f {} {yield; puts \"unfinished\"}\ncoroutine c f\nputs end\n",
                "end\n",
            ),
            ok(
                "repl_style",
                "proc f {} {set x 1; while 1 {set cmd [yield $x]; set x [eval $cmd]}}\ncoroutine c f; puts [c {incr x}]; puts [c {set y 4}]; puts [c {lsort [info locals]}]; puts [catch {c {error boo}} m]; puts $m; puts [info commands c]\n",
                "2\n4\ncmd x y\n1\nboo\n\n",
            ),
            ok(
                "replaces_a_procedure",
                "proc rd {} {set r {}; while {[set x [yield]] ne \"end\"} {lappend r $x}; return $r}\ncoroutine c rd; foreach x {a b c} {c $x}; puts [c end]\n",
                "a b c\n",
            ),
            ok(
                "collector",
                "proc prod {n} {yield [info coroutine]; for {set i 0} {$i<$n} {incr i} {yield $i}; return -code break}\nset p [coroutine gp prod 4]; while 1 {puts [$p]}; puts over\n",
                "0\n1\n2\n3\nover\n",
            ),
            ok(
                "break_out",
                "proc f {} {coroutine d g; yield 1; d; yield 2}; proc g {} {yield [info coroutine]; puts \"in g [info coroutine]\"}; coroutine c f; puts [c]; puts [info commands d]\n",
                "in g ::d\n2\n\n",
            ),
            ok(
                "creates_another",
                "proc f {} { yield; set ::x [info frame]; puts [dict get [info frame 0] type]}; coroutine c f; c\n",
                "source\n",
            ),
        ],
    );
}
