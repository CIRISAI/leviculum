//! The std driver never sleeps past the core's next deadline, whichever
//! branch of its event loop called the core last (LV-1448, LV-1440).
//!
//! LV-1440 found one branch (the peer-up arm) that called the core and threw
//! the deadline of its output away, so the work the core asked for waited
//! for the timer's next tick, up to a second. The audit of that fix found
//! five more branches with the same hole. 9672ded61 closed them with a fold
//! at the head of `run_event_loop`'s `loop` that walked
//! `NodeCore::next_deadline()` a second time on every turn, on top of the
//! walk each core call already makes for its output (2431: +27 % / +76 %
//! lock time per packet at 1000 / 5000 cached announces).
//!
//! The deadline now reaches the loop's sleep state through
//! `dispatch_output`, the one function every core output in the loop goes
//! through (LV-1480): it folds the output's `next_deadline_ms` into
//! `next_poll` itself and returns nothing, so no caller can drop it. A
//! deadline a `CoreProcessor` hook leaves in the core reaches it the same
//! way: `processor::run_event_tap` and `processor::run_tick` read it under
//! the lock the hook ran in.
//!
//! The behavioural tests in `driver/mod.rs` (`*_paced_*_leaves_at_the_core_
//! deadline`, `an_on_tick_deadline_*`) can only cover the branches that exist
//! today. This guard reads the driver's source and fails when the shape that
//! keeps the deadline is gone:
//!
//! 1. `dispatch_output` takes `next_poll: &mut tokio::time::Instant`, returns
//!    no value, and folds `output.next_deadline_ms` into it through
//!    `fold_core_deadline`;
//! 2. every call of `dispatch_output` outside the tests hands it the loop's
//!    `next_poll` (nothing else, no `let _ =`);
//! 3. the loop itself walks no `next_deadline()`: the head's second walk is
//!    gone and stays gone;
//! 4. both processor hooks read the core's deadline after the hook ran;
//! 5. the loop sleeps on `next_poll` exactly once, and every other sleep in
//!    it waits on an instant named in [`OTHER_WAKES`], none of which is
//!    derived from a core deadline. A new sleep fails here until someone
//!    decides which kind it is.
//!
//! `a_dropped_deadline_is_caught` plants the shapes that lose a deadline
//! into a copy of the source and holds the checks to reporting each.

use std::fs;
use std::path::Path;

/// The sleeps in the loop that are not the core's timer, with what they
/// wait for. `t` is the binding of the `match <wake> { Some(t) => ... }`
/// shape the optional arms share; its wake is checked separately.
const OTHER_WAKES: &[(&str, &str)] = &[
    (
        "retry_wake_instant",
        "the earliest retry-queue head's interface slot (driver state)",
    ),
    (
        "autoconnect_wake",
        "the auto-connect reconcile interval (driver state)",
    ),
    (
        "discovery_announce_wake",
        "the interface-discovery announcer's job interval (driver state)",
    ),
];

/// The periodic storage flush timer, a driver interval.
const FLUSH_WAKE: &str = "next_flush";

fn read_src(rel: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn driver_source() -> String {
    read_src("src/driver/mod.rs")
}

/// The code of `src` with every `//` comment removed, line structure kept.
fn strip_comments(src: &str) -> String {
    src.lines()
        .map(|line| match line.find("//") {
            Some(at) => &line[..at],
            None => line,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The source of `driver/mod.rs` before its `mod tests`, comments stripped.
fn production(src: &str) -> String {
    let end = src
        .find("\n#[cfg(test)]\nmod tests {")
        .expect("driver/mod.rs has its `mod tests` at the top level");
    strip_comments(&src[..end])
}

/// The text of the top-level item that starts with `start`, up to the
/// closing brace in column 0, comments stripped.
fn top_level_item(src: &str, start: &str) -> String {
    let at = src
        .find(start)
        .unwrap_or_else(|| panic!("`{}` is defined at the top level", start.trim()));
    let len = src[at + 1..]
        .find("\n}\n")
        .unwrap_or_else(|| panic!("`{}` ends with a brace in column 0", start.trim()));
    strip_comments(&src[at..at + 1 + len])
}

/// The body of `run_event_loop`, comments stripped.
fn event_loop_body(src: &str) -> String {
    top_level_item(src, "\nasync fn run_event_loop(")
}

/// Each call of `dispatch_output(` in `code` (not its definition), as the
/// text of its argument list, parentheses balanced.
fn dispatch_calls(code: &str) -> Vec<String> {
    let mut calls = Vec::new();
    for (at, _) in code.match_indices("dispatch_output(") {
        if code[..at].ends_with("fn ") {
            continue;
        }
        let open = at + "dispatch_output".len();
        let mut depth = 0usize;
        let mut end = open;
        for (i, c) in code[open..].char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = open + i;
                        break;
                    }
                }
                _ => {}
            }
        }
        calls.push(code[open + 1..end].to_string());
    }
    calls
}

/// Everything wrong with how `src` (the whole of `driver/mod.rs`) carries
/// the core's deadline to the loop's sleep, one line per finding; empty when
/// nothing is.
fn deadline_findings(src: &str) -> Vec<String> {
    let code = production(src);
    let mut findings = Vec::new();

    // 1. The signature: takes next_poll, returns nothing.
    let def = top_level_item(&code, "\nfn dispatch_output(");
    let sig = &def[..def.find('{').map_or(def.len(), |at| at + 1)];
    if !sig.contains("next_poll: &mut tokio::time::Instant") {
        findings.push(format!(
            "dispatch_output does not take `next_poll: &mut tokio::time::Instant`: \
             the deadline of an output has no way into the loop's sleep. Signature:\n{sig}"
        ));
    }
    if sig.contains("->") {
        findings.push(format!(
            "dispatch_output returns a value: a caller can drop it, and a deadline \
             dropped there waits for the timer's next tick (LV-1440). Signature:\n{sig}"
        ));
    }
    // ... and folds the output's own deadline.
    let folds_output = def.match_indices("fold_core_deadline(").any(|(at, _)| {
        let call = &def[at..];
        let call = &call[..call.find(';').unwrap_or(call.len())];
        call.contains("next_poll") && call.contains("output.next_deadline_ms")
    });
    if !folds_output {
        findings.push(
            "dispatch_output does not fold `output.next_deadline_ms` into `next_poll` \
             through fold_core_deadline"
                .to_string(),
        );
    }

    // 2. Every call hands it the loop's next_poll, and none drops anything.
    if code.contains("let _ = dispatch_output(") {
        findings.push("a call site drops what dispatch_output returns (`let _ =`)".to_string());
    }
    for call in dispatch_calls(&code) {
        let last = call
            .trim()
            .trim_end_matches(',')
            .rsplit(',')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        if last != "&mut next_poll" && last != "next_poll" {
            findings.push(format!(
                "a dispatch_output call hands it `{last}` instead of the loop's \
                 next_poll: the deadline it folds goes nowhere"
            ));
        }
    }

    // 3. The loop walks no deadline of its own.
    let body = event_loop_body(&code);
    if body.contains(".next_deadline()") {
        findings.push(
            "run_event_loop walks NodeCore::next_deadline() itself: every output \
             already carries it, a second walk costs the lock time LV-1480 removed"
                .to_string(),
        );
    }
    findings
}

/// Everything wrong with how `src` (the whole of `driver/processor.rs`)
/// carries a deadline a hook left in the core.
fn processor_findings(src: &str) -> Vec<String> {
    let code = strip_comments(src);
    let mut findings = Vec::new();
    for hook in [
        "\npub(crate) fn run_event_tap(",
        "\npub(crate) fn run_tick(",
    ] {
        let body = top_level_item(&code, hook);
        if !body.contains(".next_deadline()") {
            findings.push(format!(
                "{} does not read the core's deadline after the hook ran: a hook \
                 that changes the core and returns no deadline is slept past",
                hook.trim()
            ));
        }
    }
    findings
}

#[test]
fn every_output_folds_its_deadline_into_the_loops_sleep() {
    let findings = deadline_findings(&driver_source());
    assert!(
        findings.is_empty(),
        "the core's deadline can be lost on its way to the loop's sleep:\n{}",
        findings.join("\n")
    );
}

#[test]
fn the_processor_hooks_carry_the_cores_deadline() {
    let findings = processor_findings(&read_src("src/driver/processor.rs"));
    assert!(findings.is_empty(), "{}", findings.join("\n"));
}

/// The produced probes: each shape that loses a deadline, planted into a
/// copy of the real source at one of the sites that dropped it before
/// LV-1480 (the timer arm's `on_tick` output), is reported.
#[test]
fn a_dropped_deadline_is_caught() {
    let src = driver_source();
    assert!(
        deadline_findings(&src).is_empty(),
        "premise: the real source is clean"
    );
    let site = "                            tick_output,\n";
    assert_eq!(
        src.matches(site).count(),
        1,
        "premise: the timer arm dispatches `tick_output` at one site"
    );

    // A return value, dropped at the site.
    let returning = src
        .replacen(
            "    next_poll: &mut tokio::time::Instant,\n) {",
            "    next_poll: &mut tokio::time::Instant,\n) -> Option<Duration> {",
            1,
        )
        .replacen(
            &format!("dispatch_output(\n{site}"),
            &format!("let _ = dispatch_output(\n{site}"),
            1,
        );
    assert_ne!(returning, src, "premise: the probe changed the source");
    let found = deadline_findings(&returning);
    assert!(
        found.iter().any(|f| f.contains("returns a value"))
            && found.iter().any(|f| f.contains("`let _ =`")),
        "a returning dispatch_output dropped at a site is reported: {found:?}"
    );

    // A throwaway sleep state at the site.
    let at = src.find(site).expect("site");
    let tail = &src[at..];
    let arg = tail
        .find("&mut next_poll")
        .expect("the site hands next_poll");
    let mut throwaway = src.clone();
    throwaway.replace_range(
        at + arg..at + arg + "&mut next_poll".len(),
        "&mut tokio::time::Instant::now()",
    );
    let found = deadline_findings(&throwaway);
    assert!(
        found
            .iter()
            .any(|f| f.contains("`&mut tokio::time::Instant::now()`")),
        "a call handed a throwaway sleep state is reported: {found:?}"
    );

    // The head's second walk, back.
    let walk = src.replacen(
        "            let now_ms = core.now_ms();\n",
        "            let now_ms = core.now_ms();\n            let _ = core.next_deadline();\n",
        1,
    );
    assert_ne!(walk, src, "premise: the head reads now_ms under its lock");
    let found = deadline_findings(&walk);
    assert!(
        found
            .iter()
            .any(|f| f.contains("walks NodeCore::next_deadline()")),
        "a walk in the loop is reported: {found:?}"
    );

    // A hook that no longer reads the core's deadline.
    let processor = read_src("src/driver/processor.rs");
    assert!(processor_findings(&processor).is_empty(), "premise");
    let blind = processor.replace(".next_deadline()", ".now_ms()");
    assert_eq!(
        processor_findings(&blind).len(),
        2,
        "both hooks are reported when they do not read the deadline"
    );
}

#[test]
fn the_loop_sleeps_on_the_cores_timer_in_one_place() {
    let src = driver_source();
    let body = event_loop_body(&src);
    let select_at = body
        .find("tokio::select!")
        .expect("the loop has a tokio::select!");

    assert!(
        !body.contains("time::sleep("),
        "run_event_loop must not sleep for a duration: every wait is an arm \
         of its select on a named instant"
    );

    let mut on_next_poll = 0;
    let mut on_flush = 0;
    let mut on_other = Vec::new();
    for (at, _) in body.match_indices("sleep_until(") {
        let arg = &body[at + "sleep_until(".len()..];
        let arg = &arg[..arg.find(')').expect("sleep_until call closes")];
        match arg.trim() {
            "next_poll" => {
                assert!(at > select_at, "the timer arm sleeps inside the select");
                on_next_poll += 1;
            }
            FLUSH_WAKE => on_flush += 1,
            "t" => {
                let before = &body[..at];
                let m = before.rfind("match ").expect("`t` is bound by a match");
                let wake = before[m + "match ".len()..]
                    .split_whitespace()
                    .next()
                    .expect("match has a scrutinee");
                assert!(
                    OTHER_WAKES.iter().any(|(name, _)| *name == wake),
                    "run_event_loop sleeps on `{wake}`, which is neither \
                     next_poll nor a driver wake listed in OTHER_WAKES; if it \
                     is derived from a core deadline it must go through \
                     next_poll instead"
                );
                on_other.push(wake.to_string());
            }
            other => panic!(
                "run_event_loop sleeps until `{other}`, which is neither \
                 next_poll nor a listed driver wake; if it is derived from a \
                 core deadline it must go through next_poll instead"
            ),
        }
    }
    assert_eq!(on_next_poll, 1, "one timer arm sleeps on next_poll");
    assert_eq!(on_flush, 1, "one flush arm sleeps on {FLUSH_WAKE}");
    on_other.sort();
    let mut listed: Vec<String> = OTHER_WAKES.iter().map(|(n, _)| n.to_string()).collect();
    listed.sort();
    assert_eq!(
        on_other, listed,
        "every listed driver wake is slept on once, and nothing else"
    );
}
