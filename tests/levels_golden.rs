//! Call levels, frame variables and namespaces across nested scripts and chunks.

mod golden;

use golden::ok;

#[test]
fn pinned() {
    golden::check(
        "levels_golden",
        &[
            ok("a_qualified_procedure_runs_in_its_namespace", "namespace eval ::n {variable v 3; proc h {} {return helper}}\nproc ::n::f {} {variable v; incr v; list $v [namespace current] [h]}\nputs [::n::f],$::n::v\nproc n::g {a} {variable w $a; f}\nputs [n::g 4],$n::w\nnamespace eval m {proc ::n::k {} {namespace current}; puts [::n::k]}\n", "4 ::n helper,4\n5 ::n helper,4\n::n\n"),
            ok("levels_count_through_nested_scripts", "proc lv {} {eval {info level}}\nproc up {} {uplevel 1 {info level}}\nproc two {} {up}\nproc words {a} {eval {info level 0}}\neval {proc far {args} {list [info level] [info level 0] [info level -1]}}\nproc near {x} {far $x b}\nputs [list [lv] [two] [words 7] [near 3]]\nputs [catch {uplevel 3 {set x}} m],$m\n", "1 1 {words 7} {2 {far 3 b} {near 3}}\n1,bad level \"3\"\n"),
            ok("nested_scripts_keep_their_namespace", "namespace eval n {\n  variable v 3\n  proc a {x} {return a$x}\n  proc b {} {eval a 1}\n  proc c {s} {eval $s}\n  proc d {l} {foreach x $l {lappend r [{*}$x]}; return $r}\n  proc e {} {set body {a 9}; if 1 $body}\n  proc k {} {lsort -command cmp {3 1 2}}\n  proc cmp {a b} {expr {$a - $b}}\n  proc s {} {variable v; subst {[a 7] $v}}\n  proc t {} {subst {$v}}\n  proc o {} {apply [list {x} {a $x} [namespace current]] 4}\n  proc w {} {uplevel 1 {namespace current}}\n}\nputs [list [n::b] [n::c {a 2}] [n::d {{a 1} {a 2}}] [n::e] [n::k] [n::s] [n::o] [n::w]]\nputs [n::c {namespace current}]\nputs [catch n::t m],$m\nnamespace eval n {eval {proc made {} {return made}; set v 11}}\nputs [n::made],$n::v\n", "a1 a2 {a1 a2} a9 {1 2 3} {a7 3} a4 ::\n::n\n1,can't read \"v\": no such variable\nmade,11\n"),
            ok("nested_scripts_reach_linked_names", "namespace eval n {\n  variable v 5\n  variable arr\n  array set arr {a 1}\n  proc p {} {variable v; eval {incr v}; set z v; incr $z; return $v}\n  proc q {} {variable arr; eval [list set arr(a) 9]; uplevel 0 {set arr(b) 3}; lsort [array get arr]}\n  proc r {body} {variable v; uplevel 1 $body}\n}\nputs [n::p],$n::v\nputs [n::q]\nproc f {} {set k 3; n::r {incr k}; return $k}\nputs [f]\nproc lnk {vn} {upvar 1 $vn x; eval {incr x}; uplevel 0 {append x !}}\nproc g {} {set a 1; lnk a; return $a}\nputs [g]\nproc outer {} {global gg; inner; return $gg}\nproc inner {} {uplevel 1 {set gg 12}}\nputs [outer],$gg\nproc late {} {eval {global gg}; eval {incr gg}}\nputs [late],$gg\n", "7,7\n3 9 a b\n4\n2!\n12,12\n13,13\n"),
            ok("procedures_called_from_nested_scripts_see_globals", "set y 5\nproc g {} {global y; incr y; return $y}\nproc f {} {set z 1; eval {g}}\nputs [f],$y\nproc h {} {set y local; uplevel 0 {g}; set c g; $c; return $y}\nputs [h],$y\nproc both {} {global y; eval {incr y; g; incr y}; return $y}\nputs [both]\n", "6,6\nlocal,8\n11\n"),
            ok("sourced_procedures_reach_their_callers_frame", "set f [open lib.tcl w]\nputs $f {\nproc addto {listVar args} {upvar 1 $listVar l; foreach a $args {lappend l $a}}\nproc withbody {v items body} {upvar 1 $v x; foreach x $items {uplevel 1 $body}}\nproc put {arr k v} {upvar 1 $arr a; set a($k) $v}\nproc addthrough {name} {upvar 1 $name n; addto n deep}\n}\nclose $f\nsource lib.tcl\nfile delete lib.tcl\nproc main {} {\n  addto lst a b\n  set n 0\n  withbody i {1 2 3} {incr n $i}\n  put arr k 1\n  addthrough lst\n  list $lst $n [array get arr] $i\n}\nputs [main]\naddto top 1 2\nputs $top\nproc outer {} {set c 5; eval {proc bump {vn} {upvar $vn v; incr v}}; bump c; return $c}\nputs [outer]\n", "{a b deep} 6 {k 1} 3\n1 2\n6\n"),
        ],
    );
}
