//! How a check's lines name the share of the tables they are about (`struct_monitors::words`): in
//! the words its signals give, and nowhere in the default ones.

mod support;

use struct_monitors::signals::{Level, Recorded};
use struct_monitors::words::Words;
use support::*;

/// A caller's words, every slot filled, as a caller whose tables hold many shares fills them.
const SHARD: Words = Words {
    field: " shard=",
    prose: " for shard ",
    aside: ", shard ",
    whose: "shard ",
    possessive: " shard's",
    list: " shards=",
};

/// Every line a check of a breach that pages logs, with its level, in the words `words`.
fn lines_of_a_page(words: Words) -> Vec<(Level, String)> {
    let mut world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(25.0))],
    );
    world.signals = Recorded {
        words,
        ..Recorded::default()
    };
    assert_eq!(world.check().outcome, "completed");
    let lines = world.signals.lines.lock().unwrap().clone();
    assert!(
        lines
            .iter()
            .any(|(_, line)| line.starts_with("monitor_evaluator.transition_committed")),
        "{lines:?}"
    );
    lines
}

/// The text a traces check records when its Observation encodings can't be read, in `scope` and
/// the words `words`.
fn encodings_unavailable(words: Words, scope: struct_ql::scope::ReadScope) -> String {
    let mut world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(3.0))],
    );
    world.signals = Recorded {
        words,
        ..Recorded::default()
    };
    *world.host.read_scope.lock().unwrap() = Some(scope);
    world.store.fail_next("encoding_version");
    world.check();
    let lines: Vec<String> = world
        .signals
        .lines
        .lock()
        .unwrap()
        .iter()
        .map(|(_, line)| line.clone())
        .collect();
    let recorded = format!("{:?}\n{}", world.store.dump(), lines.join("\n"));
    let start = recorded
        .find("Observation encodings unavailable")
        .unwrap_or_else(|| panic!("no encodings failure recorded: {recorded}"));
    let text = &recorded[start..];
    text[..text.find(')').map_or(text.len(), |end| end + 1)].to_string()
}

#[test]
fn a_checks_lines_name_its_share_in_its_words_and_none_in_the_default_ones() {
    // A caller's lines name the share right after the event, in its words.
    let field = SHARD.field(INSTALLATION).to_string();
    let shared = lines_of_a_page(SHARD);
    let (_, committed) = shared
        .iter()
        .find(|(_, line)| line.starts_with("monitor_evaluator.transition_committed"))
        .unwrap();
    assert!(
        committed.starts_with(&format!(
            "monitor_evaluator.transition_committed{field} monitor_id="
        )),
        "{committed}"
    );
    // The default words: no line names a share, and each is the caller's at its level, without the
    // share's field.
    let single = lines_of_a_page(Words::default());
    for (_, line) in &single {
        assert!(!line.contains("shard"), "{line}");
    }
    let unnamed: Vec<(Level, String)> = shared
        .iter()
        .map(|(level, line)| (*level, line.replace(&field, "")))
        .collect();
    assert_eq!(single, unnamed);
    // Each check's words are its own: the caller's lines again, as they were.
    assert_eq!(lines_of_a_page(SHARD), shared);
    // A text the check builds from its read scope's words: the installation's.
    let text = encodings_unavailable(
        Words::default(),
        struct_ql::scope::ReadScope::single("metrics"),
    );
    assert_eq!(
        text,
        "Observation encodings unavailable: the installation's Observation encodings couldn't be \
         read (OperationalError)"
    );
}
