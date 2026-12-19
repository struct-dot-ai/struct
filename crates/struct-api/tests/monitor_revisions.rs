//! A monitor update can name the `updatedAt` its caller read (`expectedUpdatedAt`): it is saved
//! only while the monitor is still at that revision, and is refused with 409 once another write
//! saved it since. Ending a silence says whether this call ended one (`ended`). The cases are in
//! `monitor_revisions.json`, in the conformance format.

use struct_api::conformance::{run_case, ReferenceFile};

#[tokio::test]
async fn every_case_answers_as_written() {
    let reference: ReferenceFile =
        serde_json::from_str(include_str!("monitor_revisions.json")).expect("the cases load");
    assert_eq!(reference.format, "struct-api-conformance/1");
    assert_eq!(reference.cases.len(), 5);
    let mut failures = Vec::new();
    for case in &reference.cases {
        if let Err(problem) = run_case(case).await {
            failures.push(problem);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
