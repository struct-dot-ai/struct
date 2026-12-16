use super::*;
use Argument::{Int4, Null, Text, Uuid};
use ControlForm::{Job, Run};

#[test]
fn schema_is_one_quoted_identifier_not_part_of_the_template() {
    for schema in ["", "a\0b", &"é".repeat(32)] {
        assert!(Catalog::open(schema).is_err());
    }
    let schema = "a\".{{schema}}$999";
    let catalog = Catalog::open(schema).unwrap();
    assert_eq!(catalog.schema(), schema);
    assert_eq!(catalog.controls().len(), 26);
    assert!(catalog
        .control(Job, "release_job")
        .unwrap()
        .text()
        .contains("\"a\"\".{{schema}}$999\".monitor_evaluator_jobs"));
    assert!(catalog.control(Run, "release_job").is_none());
    assert!(catalog.control(Run, "fence").is_none());
    assert!(Catalog::open(&"界".repeat(21)).is_ok());
}

#[test]
fn overlapping_names_have_different_bindings() {
    let catalog = Catalog::open("sample").unwrap();
    let control = catalog.control(Run, "release").unwrap();
    let store = catalog
        .store_entries()
        .iter()
        .find(|s| s.name() == "release")
        .unwrap();
    let declared = [(4, Text("monitor")), (5, Uuid([1; 16]))];
    let cast = [
        (4, Text("monitor")),
        (5, Text("00000000-0000-4000-8000-000000000001")),
    ];
    assert_eq!(
        control.bind(&declared).unwrap(),
        [Int4(1), Int4(0), Null, declared[0].1, declared[1].1]
    );
    assert_eq!(
        store.bind(&cast).unwrap(),
        [Int4(1), Int4(0), Null, cast[0].1, cast[1].1]
    );
    assert!(control.bind(&cast).is_err());
    assert!(store.bind(&declared).is_err());
    assert!(control
        .bind(&[(1, Int4(0)), declared[0], declared[1]])
        .is_err());
}

#[test]
fn unread_positions_are_still_required() {
    let catalog = Catalog::open("sample").unwrap();
    let fence = catalog
        .store_entries()
        .iter()
        .find(|s| s.name() == "fence")
        .unwrap();
    let args = [
        (1, Text("first")),
        (2, Text("second")),
        (3, Text("00000000-0000-4000-8000-000000000001")),
    ];
    assert!(!fence.text().contains("$1"));
    assert!(fence.bind(&args[1..]).is_err());
    assert_eq!(fence.bind(&args).unwrap(), args.map(|(_, value)| value));
    let control = catalog.control(Run, "health_totals").unwrap();
    assert!(control.bind(&[(7, Argument::Float8(0.5))]).is_err());
}

#[test]
fn invalid_markers_and_bare_jobs_are_refused() {
    let catalog = Catalog::open("sample").unwrap();
    let source = catalog.control(Job, "release_job").unwrap().source;
    let sample = source.render("sample").unwrap();
    for marker in ["$0", "$01", "$3", "$", "$1x", "$18446744073709551616"] {
        assert!(check_text(source, &sample.replace("$1", marker)).is_err());
    }
    assert!(check_text(source, &sample.replacen("\"sample\".", "", 1)).is_err());
}

#[test]
fn missing_duplicate_and_reordered_statements_are_refused() {
    let mut catalog = Catalog::open("sample").unwrap();
    catalog.controls.pop().unwrap();
    assert!(catalog.check_inventory().is_err());
    catalog
        .controls
        .push(Catalog::open("sample").unwrap().controls.remove(0));
    assert!(catalog.check_inventory().is_err());
    let mut pin = pin::Pin::default();
    for source in STATEMENTS.iter().rev() {
        pin.record(
            source,
            &source.render("sample").unwrap(),
            &source.render("a\"b").unwrap(),
        );
    }
    assert!(pin.verify().is_err());
}
