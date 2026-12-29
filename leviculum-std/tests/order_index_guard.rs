//! +ciris (leviculum#124): no order index outside `bounded_map`.
//!
//! A table that evicts its oldest entry, or lets entries expire, needs their
//! order beside the entries. Kept by hand, that is a second collection which
//! every insert, refresh and removal has to keep in step with the first, and
//! which holds each key again. `leviculum_core::bounded_map` does it once, and
//! is tested against a model. A new one anywhere else fails here.
//!
//! The guard reads declarations, and knows the shapes such an index has had in
//! this tree ([`SHAPES`]). Whether one is right where it is, a person decides,
//! and says so in [`ALLOWED`].

use std::fs;
use std::path::{Path, PathBuf};

/// The sources this guard walks, repo-relative.
const GUARDED: &[&str] = &["leviculum-core/src", "leviculum-std/src"];

/// Where the order indexes belong: `bounded_map.rs` and `bounded_map/`.
const PRIMITIVES: &str = "leviculum-core/src/bounded_map";

/// How the type of an order index starts, and whether that is often something
/// else, so that only one with `order` in its name counts.
const SHAPES: &[(&str, bool)] = &[
    // By a running number, a time or a deadline.
    ("BTreeMap<u64,", false),
    ("BTreeSet<(u64,", false),
    // The keys of a map beside it, oldest first.
    ("VecDeque<", true),
    // A map as a list of pairs, oldest first.
    ("VecDeque<(", false),
];

/// File, field, and why it stays.
const ALLOWED: &[(&str, &str, &str)] = &[
    (
        "leviculum-core/src/bulk/ranges.rs",
        "all",
        "the ranges of packet numbers seen, merged as they grow",
    ),
    (
        "leviculum-core/src/bulk/session.rs",
        "data",
        "what a stream has out, by its place in the stream",
    ),
    (
        "leviculum-core/src/bulk/session.rs",
        "early",
        "what came ahead of a gap, by its place in the stream",
    ),
    (
        "leviculum-core/src/bulk/session.rs",
        "sends",
        "the open streams by their number, served in turn",
    ),
    (
        "leviculum-core/src/bulk/session.rs",
        "recvs",
        "the open streams by their number",
    ),
    (
        "leviculum-core/src/bulk/session.rs",
        "deadlines",
        "each stream has a time of its own, so they do not end in the order they were opened",
    ),
    (
        "leviculum-core/src/bulk/turns.rs",
        "groups",
        "the streams of each group by their number, of which the oldest has the turn",
    ),
    (
        "leviculum-core/src/bulk/sim.rs",
        "got",
        "the test network's own record of what arrived",
    ),
    (
        "leviculum-core/src/bulk/sim.rs",
        "waiting",
        "what a connection of the test network has not sent yet, in order",
    ),
    (
        "leviculum-core/src/bulk/sim.rs",
        "own_line",
        "the lines of the test network's peers by their number",
    ),
    (
        "leviculum-core/src/bulk/sim.rs",
        "?",
        "packets of the test network, which leave in the order they came",
    ),
    (
        "leviculum-core/src/bulk/sim.rs",
        "peers",
        "the peers of the test network in the order of their turns",
    ),
    (
        "leviculum-core/src/due.rs",
        "order",
        "whose turn it is to be looked after; the entries are in the map beside it",
    ),
    (
        "leviculum-core/src/node/mod.rs",
        "by_order",
        "a work queue: finished transfers wait here, and none is dropped for another",
    ),
    (
        "leviculum-core/src/node/link_management.rs",
        "by_deadline",
        "each receipt has a time of its own, so they do not end in the order they came",
    ),
    (
        "leviculum-std/src/egress/room.rs",
        "streams",
        "a test's record of what each session has to send",
    ),
    (
        "leviculum-std/src/file_propagation_store.rs",
        "tickets",
        "writes the disk has not confirmed: settled in order, never dropped",
    ),
    (
        "leviculum-std/src/file_propagation_store.rs",
        "by_sequence",
        "an index to read ranges from, over entries that a peer's sync asks for",
    ),
    (
        "leviculum-std/src/file_propagation_store.rs",
        "by_received",
        "an index by a time that a stored message brings along, in no order",
    ),
    (
        "leviculum-std/src/interfaces/tcp_admission.rs",
        "conns",
        "the open connections by their number: they are closed, not forgotten",
    ),
    (
        "leviculum-std/src/interfaces/ble/links.rs",
        "recent",
        "the last ten seconds of removals, one address as often as it came",
    ),
    (
        "leviculum-std/src/rpc/radio_cache.rs",
        "entries",
        "as in Python, a packet heard twice is held twice and the older one answers",
    ),
];

/// Source text without comments, each run of white space as one blank, and
/// for each byte of it the line it came from.
fn normalized(source: &str) -> (String, Vec<usize>) {
    let mut text = String::new();
    let mut lines = Vec::new();
    for (number, line) in source.lines().enumerate() {
        let code = line.split("//").next().unwrap_or_default();
        for word in code.split_whitespace() {
            // `Map<` and its `Key` may stand on two lines.
            if !text.ends_with(['<', '(']) {
                text.push(' ');
            }
            text.push_str(word);
            lines.resize(text.len(), number + 1);
        }
    }
    (text, lines)
}

/// The name a type at `at` is declared under, `"?"` if it has none of its own.
/// `None` for a local, which is gone before it can fall out of step.
fn declared_name(text: &str, at: usize) -> Option<&str> {
    let before = &text[..at];
    if before.ends_with("::<") {
        return None; // `collect::<..>()`
    }
    let Some((head, wrappers)) = before.rsplit_once(": ") else {
        return Some("?");
    };
    if wrappers.contains([';', '{', '}', '=', ')']) {
        return Some("?"); // the name belongs to something before
    }
    let start = head
        .rfind(|c: char| !(c.is_alphanumeric() || c == '_'))
        .map_or(0, |i| i + 1);
    let (statement, name) = head.split_at(start);
    let is_local = statement.ends_with("let ") || statement.ends_with("let mut ");
    (!is_local).then_some(name)
}

/// Line and name of everything declared in one of [`SHAPES`].
fn order_indexes(source: &str) -> Vec<(usize, String)> {
    let (text, lines) = normalized(source);
    let mut found = Vec::new();
    for (shape, needs_name) in SHAPES {
        for (at, _) in text.match_indices(shape) {
            let name = declared_name(&text, at);
            let name = name.filter(|name| !needs_name || name.contains("order"));
            found.extend(name.map(|name| (lines[at], name.to_string())));
        }
    }
    found.sort();
    found.dedup();
    found
}

/// A file that holds nothing but tests. The `mvr_` ones each reproduce one
/// defect, on a medium of their own.
fn is_test_code(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    name == "tests.rs" || name.starts_with("mvr_")
}

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|e| panic!("read {}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") && !is_test_code(&path) {
            out.push(path);
        }
    }
}

#[test]
fn an_order_index_belongs_in_bounded_map() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    assert!(
        root.join(PRIMITIVES).with_extension("rs").exists(),
        "{PRIMITIVES}.rs is gone, so this guard points at nothing"
    );
    let mut sources = Vec::new();
    for dir in GUARDED {
        rust_sources(&root.join(dir), &mut sources);
    }
    sources.sort();

    let mut unused = ALLOWED.to_vec();
    let mut new = Vec::new();
    for path in &sources {
        let file = path.strip_prefix(root).unwrap().to_str().unwrap();
        if file.starts_with(PRIMITIVES) {
            continue;
        }
        let source = fs::read_to_string(path).unwrap_or_else(|e| panic!("read {file}: {e}"));
        for (line, name) in order_indexes(&source) {
            let is_this = |(f, n, _): &(&str, &str, &str)| *f == file && *n == name;
            if ALLOWED.iter().any(is_this) {
                unused.retain(|entry| !is_this(entry));
            } else {
                new.push(format!("{file}:{line}: `{name}`"));
            }
        }
    }
    assert!(
        new.is_empty(),
        "an order index outside leviculum_core::bounded_map. If one of the maps \
         there can do it, use that. If not, say why in ALLOWED:\n  {}",
        new.join("\n  ")
    );
    assert!(
        unused.is_empty(),
        "allowed, but no longer there: {unused:?}"
    );
}

/// The guard finds each shape however it is written, and nothing beside it.
#[test]
fn a_planted_order_index_is_found() {
    let planted = "
        struct Cache {
            entries: HashMap<Key, Value>,
            seen_order: VecDeque<Key>,
            by_age: Mutex<std::collections::BTreeMap<
                u64,
                Key,
            >>,
            /// `BTreeMap<u64, Key>` in a comment is none.
            pub(crate) deadlines:
                BTreeSet<(u64, Key)>,
            recent: VecDeque<(Key, Value)>,
            queue: VecDeque<Frame>,
            by_key: BTreeMap<Key, u64>,
        }
        struct Tickets(BTreeMap<u64, Ticket>);
        fn count(all: &[u64]) {
            let mut hits: BTreeMap<u64, usize> = BTreeMap::new();
            let same = all.iter().map(|n| (*n, 1)).collect::<BTreeMap<u64, usize>>();
        }
    ";
    let found = order_indexes(planted);
    let found: Vec<(usize, &str)> = found.iter().map(|(l, n)| (*l, n.as_str())).collect();
    assert_eq!(
        found,
        [
            (4, "seen_order"),
            (5, "by_age"),
            (11, "deadlines"),
            (12, "recent"),
            (16, "?")
        ]
    );
}
