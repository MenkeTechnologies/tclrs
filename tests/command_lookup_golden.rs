//! Which command a name reaches — command paths, aliases, ensembles and the handlers of unknown names — against answers recorded from the reference interpreter.

mod golden;

use golden::{failing, ok};

#[test]
fn pinned() {
    golden::check(
        "command_lookup_golden",
        &[
            ok(
                "path_reaches_a_sibling",
                "proc helper {} {return global}\nnamespace eval lib {proc helper2 {} {return h2}; proc f {} {return libf}; proc puts2 x {puts \"<$x>\"}}\nnamespace eval app {namespace path ::lib; puts [helper2]; puts [namespace path]; proc g {} {list [f] [helper]}}\nputs [app::g]; puts [namespace eval app {namespace which f}]; puts [namespace eval app {namespace origin f}]\n",
                "h2\n::lib\nlibf global\n::lib::f\n::lib::f\n",
            ),
            ok(
                "path_before_global",
                "proc who {} {return global}\nnamespace eval lib {proc who {} {return lib}}\nnamespace eval app {puts [who]; namespace path ::lib; puts [who]; proc p {} {who}; proc q {} {set c who; $c}}\nputs [app::p][app::q]\nnamespace eval app {proc who {} {return own}}\nputs [app::p][app::q]\nnamespace eval app {namespace path {}}; rename app::who {}; puts [app::p]\n",
                "global\nlib\nliblib\nownown\nglobal\n",
            ),
            ok(
                "path_mathop",
                "namespace eval calc {namespace path ::tcl::mathop; proc sum args {+ {*}$args}; proc dbl x {* $x 2}}\nputs [calc::sum 1 2 3]; puts [calc::dbl 4]\nnamespace path ::tcl::mathop; puts [+ 1 2]; puts [namespace path]\n",
                "6\n8\n3\n::tcl::mathop\n",
            ),
            ok(
                "path_computed",
                "namespace eval a {proc x {} {return ax}}; namespace eval b {proc y {} {return by}}\nnamespace eval c {namespace path [list [namespace parent]::a ::b]; puts [x][y]; puts [namespace path]}\n",
                "axby\n::a ::b\n",
            ),
            ok(
                "path_shadows_a_builtin",
                "namespace eval lib {proc string args {return \"mine $args\"}}\nnamespace eval app {namespace path ::lib; puts [string length abc]; proc p {} {string length abcd}}\nputs [app::p]; puts [string length abc]\n",
                "mine length abc\nmine length abcd\n3\n",
            ),
            ok(
                "path_errors",
                "puts [catch {namespace path ::nope} m]; puts $m\nputs [catch {namespace path a b} m]; puts $m\nputs [catch {namespace eval q {namespace path rel}} m]; puts $m\nputs [catch {namespace path \"\\{\"} m]; puts $m\n",
                "1\nnamespace \"::nope\" not found\n1\nwrong # args: should be \"namespace path ?pathList?\"\n1\nnamespace \"rel\" not found in \"::q\"\n1\nunmatched open brace in list\n",
            ),
            ok(
                "path_deleted",
                "namespace eval lib {proc f {} {return libf}}; namespace eval app {namespace path ::lib; proc g {} {f}}\nputs [app::g]; namespace delete lib; puts [catch app::g m]; puts $m; puts [namespace eval app {namespace path}]\n",
                "libf\n1\ninvalid command name \"f\"\n\n",
            ),
            ok(
                "path_object",
                "namespace eval lib {oo::class create K {method m {} {return m}}}\nnamespace eval app {namespace path ::lib; set k [K new]; puts [$k m]}\n",
                "m\n",
            ),
            failing(
                "path_oo_define",
                "oo::class create A {method m {} {return m}}\nnamespace eval app {namespace path {::lib ::oo}; puts [info object isa object ::A]}\n",
                "",
                "namespace \"::lib\" not found\n    while executing\n\"namespace path {::lib ::oo}\"\n    (in namespace eval \"::app\" script line 1)\n    invoked from within\n\"namespace eval app {namespace path {::lib ::oo}; puts [info object isa object ::A]}\"\n    (file \"path_oo_define.tcl\" line 2)\n",
                1,
            ),
            ok(
                "unknown_handler",
                "proc unknown args {puts \"unk $args\"; return r}\nputs [foozle 1 2]; set c zork; puts [$c 1 {a b}]; proc p {} {nope x}; puts [p]\nputs [catch {::zip::zap 1} m]; puts $m\n",
                "unk foozle 1 2\nr\nunk zork 1 {a b}\nr\nunk nope x\nr\nunk ::zip::zap 1\n0\nr\n",
            ),
            ok(
                "unknown_defines",
                "proc unknown {name args} {proc ::$name args \"return \\[list $name \\$args\\]\"; uplevel 1 [list $name {*}$args]}\nputs [foo 1 2]; puts [foo 3]; puts [bar]\n",
                "foo {1 2}\nfoo 3\nbar {}\n",
            ),
            ok(
                "unknown_sees_the_caller",
                "proc unknown {name args} {upvar 1 v v; append v \"-$name\"; return $v}\nproc p {} {set v 1; zork; return $v}\nputs [p]\n",
                "1-zork\n",
            ),
            ok(
                "unknown_raises",
                "proc unknown {name args} {error \"no $name\"}\nputs [catch {zork 1} m o]; puts $m; puts [dict get $o -errorinfo]\n",
                "1\nno zork\nno zork\n    while executing\n\"error \"no $name\"\"\n    (procedure \"::unknown\" line 1)\n    invoked from within\n\"zork 1\"\n",
            ),
            ok(
                "namespace_unknown",
                "namespace eval n {proc h args {return \"h $args\"}; namespace unknown ::n::h; puts [foo 1]; proc p {} {bar 2}; puts [namespace unknown]}\nputs [n::p]; puts [catch {foo 1} m]; puts $m; puts [namespace unknown]\nnamespace eval n {namespace unknown {}}; puts [catch n::p m]; puts $m; puts <[namespace eval n {namespace unknown}]>\nnamespace unknown {list got}; puts [zork a b]; puts [namespace unknown]; puts [catch {namespace unknown a b} m]; puts $m\n",
                "h foo 1\n::n::h\nh bar 2\n1\ninvalid command name \"foo\"\n::unknown\n1\ninvalid command name \"bar\"\n<>\ngot zork a b\nlist got\n1\nwrong # args: should be \"namespace unknown ?script?\"\n",
            ),
            ok(
                "alias_basic",
                "puts [interp alias {} ll {} llength]; puts [ll {a b c}]; puts [interp alias {} ll]; puts [interp aliases {}]; puts [interp aliases]\nputs <[interp alias {} ll {}]>; puts [catch {ll x} m]; puts $m; puts [catch {interp alias {} ll {}} m]; puts $m; puts <[interp alias {} nope]>\n",
                "ll\n3\nllength\nll\nll\n<>\n1\ninvalid command name \"ll\"\n1\nalias \"ll\" not found\n<>\n",
            ),
            ok(
                "alias_prefix",
                "interp alias {} add {} ::tcl::mathop::+ 10; puts [add 1 2]; puts [interp alias {} add]\nproc say {a b} {return \"$a:$b\"}; interp alias {} hey {} say hello; puts [hey x]; puts [catch {hey} m]; puts $m; puts [catch {hey 1 2} m o]; puts [dict get $o -errorinfo]\n",
                "13\n::tcl::mathop::+ 10\nhello:x\n1\nwrong # args: should be \"hey b\"\n1\nwrong # args: should be \"hey b\"\n    while executing\n\"hey 1 2\"\n",
            ),
            ok(
                "alias_in_a_frame",
                "interp alias {} s {} set; proc p {} {s x 5; incr x; return $x}; puts [p]; s y 7; puts $y\ninterp alias {} up {} uplevel 1; proc q {} {up {set z 1}}; q; puts $z\n",
                "6\n7\n1\n",
            ),
            ok(
                "alias_replaces",
                "proc f {} {return proc}; puts [f]; interp alias {} f {} list a; puts [f b]; puts [info procs f]<[info commands f]>; proc f {} {return again}; puts [f]; puts [interp aliases {}]\n",
                "proc\na b\n<f>\nagain\n\n",
            ),
            ok(
                "alias_renamed",
                "interp alias {} a {} list 1; rename a b; puts [b 2]; puts [interp aliases {}]; puts [interp alias {} a]; puts [catch {a 2} m]; puts $m; rename b {}; puts [interp aliases {}]\n",
                "1 2\na\nlist 1\n1\ninvalid command name \"a\"\n\n",
            ),
            ok(
                "alias_namespace",
                "namespace eval n {proc t args {return \"n::t $args\"}}; interp alias {} ::n::al {} ::n::t z; puts [n::al y]; puts [namespace eval n {al w}]; puts [interp alias {} ::n::al]; puts [namespace which ::n::al]\nnamespace eval n {interp alias {} loc {} n::t}; puts [loc 1]\n",
                "n::t z y\nn::t z w\n::n::t z\n::n::al\nn::t 1\n",
            ),
            ok(
                "alias_builtin",
                "rename puts _puts; interp alias {} puts {} _puts; puts hi; interp alias {} string {} list S; puts [string length abc]\n",
                "hi\nS length abc\n",
            ),
            ok(
                "alias_loop",
                "interp alias {} x {} y; puts [catch {interp alias {} y {} x} m]; puts $m; puts [catch {y} m]; puts $m; puts [catch {x} m]; puts $m\n",
                "1\ncannot define or rename alias \"y\": would create a loop\n1\ninvalid command name \"y\"\n1\ninvalid command name \"y\"\n",
            ),
            ok(
                "alias_errors",
                "foreach s {{interp} {interp alias} {interp alias {}} {interp alias {} a {}  } {interp nope} {interp alias {} a b} {interp aliases a b} {interp alias nope a {} b} {interp eval {}} {interp exists} {interp exists a b} {interp issafe a b}} {puts [catch $s m]; puts $m}\n",
                "1\nwrong # args: should be \"interp cmd ?arg ...?\"\n1\nwrong # args: should be \"interp alias childPath childCmd ?parentPath parentCmd? ?arg ...?\"\n1\nwrong # args: should be \"interp alias childPath childCmd ?parentPath parentCmd? ?arg ...?\"\n1\nalias \"a\" not found\n1\nbad option \"nope\": must be alias, aliases, bgerror, cancel, children, create, debug, delete, eval, exists, expose, hide, hidden, issafe, invokehidden, limit, marktrusted, recursionlimit, share, target, or transfer\n1\nwrong # args: should be \"interp alias childPath childCmd ?parentPath parentCmd? ?arg ...?\"\n1\nwrong # args: should be \"interp aliases ?path?\"\n1\ncould not find interpreter \"nope\"\n1\nwrong # args: should be \"interp eval path arg ?arg ...?\"\n0\n1\n1\nwrong # args: should be \"interp exists ?path?\"\n1\nwrong # args: should be \"interp issafe ?path?\"\n",
            ),
            ok(
                "alias_computed",
                "set n dyn; interp alias {} $n {} list d; puts [dyn 1]; foreach {a t} {u {string toupper} l {string tolower}} {interp alias {} $a {} {*}$t}; puts [u abc][l ABC]\n",
                "d 1\nABCabc\n",
            ),
            ok(
                "interp_self",
                "puts [interp eval {} {set q 4}]; puts $q; puts [interp eval {} set q 5]; puts [interp exists {}]; puts [interp exists nope]; puts [interp issafe]; puts [interp issafe {}]; puts <[interp children]>; puts <[interp slaves {}]>\nproc p {} {set loc 1; interp eval {} {info exists loc}}; puts [p]\n",
                "4\n4\n5\n1\n0\n0\n0\n<>\n<>\n1\n",
            ),
            ok(
                "alias_trace_and_info",
                "interp alias {} k {} expr 1 +; puts [k 2]; proc p {} {k 5}; puts [p]; puts [info commands k]; puts [namespace origin k]\n",
                "3\n6\nk\n::k\n",
            ),
            ok(
                "alias_to_method",
                "oo::class create C {variable v; constructor {} {set v 0}; method inc {{n 1}} {incr v $n}}; C create c; interp alias {} bump {} c inc; puts [bump][bump 5]\n",
                "16\n",
            ),
            ok(
                "unknown_renamed",
                "rename unknown _orig; proc unknown {args} {puts \"miss $args\"; uplevel 1 [list _orig {*}$args]}\nputs [catch {zork 1 2} m]; puts $m; puts [info commands _orig]; puts [info commands unknown]\n",
                "miss zork 1 2\n1\ninvalid command name \"zork\"\n_orig\nunknown\n",
            ),
            ok(
                "unknown_library",
                "puts [info commands unknown]; puts [catch {unknown foo 1} m]; puts $m; puts [namespace unknown]\n",
                "unknown\n1\ninvalid command name \"foo\"\n::unknown\n",
            ),
            ok(
                "tailcall_on_a_path",
                "namespace eval lib {proc h x {return h$x}}\nnamespace eval app {namespace path ::lib; proc t {} {tailcall h 1}; puts [t]}\n",
                "h1\n",
            ),
            failing(
                "alias_error_report",
                "proc say {a} {error \"bad $a\"}\ninterp alias {} hey {} say\nproc p {} {\n  hey 1\n}\np\n",
                "",
                "bad 1\n    while executing\n\"error \"bad $a\"\"\n    (procedure \"say\" line 1)\n    invoked from within\n\"hey 1\"\n    (procedure \"p\" line 2)\n    invoked from within\n\"p\"\n    (file \"alias_error_report.tcl\" line 6)\n",
                1,
            ),
            ok(
                "alias_error_report_builtin",
                "interp alias {} up {} string toupper\ncatch {up} m; puts $m\ncatch {up a b c d e} m; puts $m\ninterp alias {} ll {} lindex\ncatch {ll \"a \\{\" 0} m; puts $m; puts $errorInfo\n",
                "wrong # args: should be \"up string ?first? ?last?\"\nwrong # args: should be \"up string ?first? ?last?\"\nunmatched open brace in list\nunmatched open brace in list\n    while executing\n\"ll \"a \\{\" 0\"\n",
            ),
            ok(
                "alias_level",
                "proc who {} {return [info level]:[info level 0]:[info level -1]}\ninterp alias {} w {} who\nproc caller {} {w}\nputs [caller]\n",
                "2:who:caller\n",
            ),
            ok(
                "alias_ensemble_subcommand",
                "namespace eval math {namespace export add; proc add {a b} {expr {$a+$b}}; namespace ensemble create}\ninterp alias {} plus {} math add\nputs [plus 1 2]; puts [catch {plus 1} m]; puts $m\n",
                "3\n1\nwrong # args: should be \"plus a b\"\n",
            ),
            failing(
                "alias_return_codes",
                "interp alias {} stop {} return -code break\nforeach x {1 2 3} {if {$x == 2} stop; puts $x}\ninterp alias {} ret {} return\nproc p {} {ret 5; return 6}\nputs [p]\n",
                "1\n",
                "invoked \"break\" outside of a loop\n    while executing\n\"foreach x {1 2 3} {if {$x == 2} stop; puts $x}\"\n    (file \"alias_return_codes.tcl\" line 2)\n",
                1,
            ),
            ok(
                "alias_in_expression_and_sort",
                "interp alias {} double {} ::tcl::mathop::* 2\nputs [expr {[double 4] + 1}]; puts [lmap x {1 2 3} {double $x}]\nproc cmp {o a b} {expr {$o * ($a - $b)}}\ninterp alias {} down {} cmp -1\nputs [lsort -command down {1 3 2}]\n",
                "9\n2 4 6\n3 2 1\n",
            ),
            ok(
                "path_ensemble_and_body",
                "namespace eval lib {proc each {v l b} {upvar 1 $v x; foreach x $l {uplevel 1 $b}}}\nnamespace eval app {namespace path ::lib; proc go {} {set s 0; each i {1 2 3} {incr s $i}; return $s}; puts [go]}\n",
                "6\n",
            ),
            ok(
                "unknown_in_a_class",
                "oo::class create C {method unknown {n args} {return \"m $n $args\"}; method go {} {zip 1}}\nproc unknown args {return \"u $args\"}\nputs [[C new] zap 1]; puts [[C new] go]\n",
                "m zap 1\nu zip 1\n",
            ),
            ok(
                "unknown_computed_and_expanded",
                "proc unknown args {return \"u $args\"}\nputs [{*}{a b c}]; set x \"p q\"; puts [$x 1]; puts [lmap f {m n} {$f $f}]; puts [eval zork 1]; puts [uplevel #0 zork 2]\n",
                "u a b c\nu {p q} 1\n{u m m} {u n n}\nu zork 1\nu zork 2\n",
            ),
            ok(
                "path_query_in_children",
                "namespace eval a {namespace eval b {namespace path {:: ::a}; puts [namespace path]}; puts [namespace path]<}\n",
                ":: ::a\n<\n",
            ),
            ok(
                "alias_rename_target",
                "proc f {} {return f1}; interp alias {} g {} f; rename f h; puts [catch g m]; puts $m; proc f {} {return f2}; puts [g]\n",
                "1\ninvalid command name \"f\"\nf2\n",
            ),
            ok(
                "alias_hides_builtin_in_proc",
                "proc p {} {return [lreverse {1 2}]}\nputs [p]\nrename lreverse _lr\ninterp alias {} lreverse {} list rev\nputs [p]\n",
                "2 1\nrev {1 2}\n",
            ),
            ok(
                "ensemble_usage",
                "namespace eval math {namespace export add sub; proc add {a b} {expr {$a+$b}}; proc sub {a b} {error \"x $a\"}; namespace ensemble create}\nforeach s {{math add 1} {math ad 1} {math add 1 2 3} {math} {math nope 1} {math sub 1 2}} {puts [catch $s m o]; puts $m; puts [dict get $o -errorinfo]; puts [dict get $o -errorcode]}\nnamespace ensemble create -command multi -map {up {string toupper} add2 {::math::add 2}}\nforeach s {{multi up} {multi add2} {multi add2 3} {multi add2 1 2}} {puts [catch $s m]; puts $m}\n",
                "1\nwrong # args: should be \"math add a b\"\nwrong # args: should be \"math add a b\"\n    while executing\n\"math add 1\"\nTCL WRONGARGS\n1\nwrong # args: should be \"math add a b\"\nwrong # args: should be \"math add a b\"\n    while executing\n\"math ad 1\"\nTCL WRONGARGS\n1\nwrong # args: should be \"math add a b\"\nwrong # args: should be \"math add a b\"\n    while executing\n\"math add 1 2 3\"\nTCL WRONGARGS\n1\nwrong # args: should be \"math subcommand ?arg ...?\"\nwrong # args: should be \"math subcommand ?arg ...?\"\n    while executing\n\"math\"\nTCL WRONGARGS\n1\nunknown or ambiguous subcommand \"nope\": must be add, or sub\nunknown or ambiguous subcommand \"nope\": must be add, or sub\n    while executing\n\"math nope 1\"\nTCL LOOKUP SUBCOMMAND nope\n1\nx 1\nx 1\n    while executing\n\"error \"x $a\"\"\n    (procedure \"::math::sub\" line 1)\n    invoked from within\n\"math sub 1 2\"\nNONE\n1\nwrong # args: should be \"multi up string ?first? ?last?\"\n1\nwrong # args: should be \"multi add2 b\"\n0\n5\n1\nwrong # args: should be \"multi add2 b\"\n",
            ),
            failing(
                "ensemble_usage_uncaught",
                "namespace eval math {namespace export add; proc add {a b} {expr {$a+$b}}; namespace ensemble create}\nproc f {} {\n  math add 1\n}\nf\n",
                "",
                "wrong # args: should be \"math add a b\"\n    while executing\n\"math add 1\"\n    (procedure \"f\" line 2)\n    invoked from within\n\"f\"\n    (file \"ensemble_usage_uncaught.tcl\" line 5)\n",
                1,
            ),
            failing(
                "ensemble_error_line",
                "namespace eval math {namespace export add\nproc add {a b} {\n\n  nosuch}; namespace ensemble create}\nmath add 1 2\n",
                "",
                "invalid command name \"nosuch\"\n    while executing\n\"nosuch\"\n    (procedure \"::math::add\" line 3)\n    invoked from within\n\"math add 1 2\"\n    (file \"ensemble_error_line.tcl\" line 5)\n",
                1,
            ),
            ok(
                "procs_listing",
                "namespace eval n {namespace export q; proc q {} {}}\nnamespace import n::q; oo::class create K; coroutine co apply {{} {yield}}; interp alias {} al {} list; proc z {} {}\nputs [lsearch -all -inline [info procs *] ?]; puts [info procs n::*]; rename z zz; puts [lsort [info procs z*]]\n",
                "q z\n::n::q\nzz\n",
            ),
            ok(
                "ensemble_builtin_in_a_frame",
                "namespace ensemble create -command v -map {up incr add lappend put set new {variable} g {global}}\nproc p {} {set x 1; v up x 4; v add l a b; v put y 9; return \"$x $l $y\"}\nputs [p]; puts [info exists x][info exists l][info exists y]\nset x 100; v up x; puts $x\nproc q {} {global x; v up x; upvar 0 x z; v up z; return $x}\nputs [q] \n",
                "5 a b 9\n000\n101\n103\n",
            ),
            ok(
                "alias_builtin_and_globals",
                "interp alias {} c {} incr\nset x 1; namespace eval n {variable k 5; proc p {} {variable k; global x; c k; c x; c fresh; return \"$k $x $fresh\"}}\nputs [n::p]; puts \"$x $n::k\"; puts [info exists fresh]\n",
                "6 2 1\n2 6\n0\n",
            ),
            ok(
                "uplevel_reaches_a_namespace_procedures_global",
                "set x 1\nnamespace eval n {\n  proc bump {} {uplevel 1 {incr x}}\n  proc named {v} {upvar 1 $v w; incr w 10}\n  proc p {} {global x; bump; named x; return [list $x [info exists ::n::x]]}\n}\nputs [n::p]; puts $x\n",
                "12 0\n12\n",
            ),
            ok(
                "alias_of_a_lambda",
                "interp alias {} foo {} ::apply [list x {set x 1}]\nputs [foo 9]; puts [catch {foo a b} m]:$m; puts [catch foo m]:$m\n",
                "1\n1:wrong # args: should be \"foo x\"\n1:wrong # args: should be \"foo x\"\n",
            ),
            ok(
                "alias_imported",
                "namespace eval a {namespace export al; interp alias {} ::a::al {} list q}\nnamespace eval b {namespace import ::a::al; puts [al 1]; set c al; puts [$c 2]; proc p {} {al 3}; puts [p]}\n",
                "q 1\nq 2\nq 3\n",
            ),
        ],
    );
}
