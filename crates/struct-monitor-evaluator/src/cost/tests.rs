use super::*;

#[test]
fn without_a_tracer_an_evaluation_records_nothing() {
    let check = CostSpans::none().check();
    let scope = check.evaluation("m1");
    assert_eq!(format!("{scope:?}"), "EvaluationCost { recording: false }");
    check.read().answered(Some(&ReadSummary {
        read_rows: 1,
        read_bytes: 1,
        elapsed_ns: 1,
    }));
    assert_eq!(*lock(&check.open), None);
}
