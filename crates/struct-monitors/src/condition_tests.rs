    use crate::monitor_cant_check::{cant_check_cause, STRUCT};
    use crate::monitor_check_retry::is_retryable_query_error;
    use crate::monitor_health::counts_as_failed_check;

    /// What this build can't run is a failed check whose error says what it is, in plain words, and
    /// is Struct's to fix: never the author's, never retried at once, never held.
    #[test]
    fn what_this_build_cant_run_is_a_failed_check_that_is_structs_to_fix() {
        let errors = [
            unsupported_error(&Refusal::unsupported(
                "trace operators (decoding parses them, and their parser isn't ported)",
            )),
            unsupported_error(&Refusal::NoTree {
                what: "filter".into(),
                text: "service.name = 'svc'".into(),
            }),
            unsupported_error(&Refusal::invalid(
                "the members of named set 'deprecated_models' weren't supplied",
            )),
            unsupported_error(&Refusal::invalid(
                "a forecast whose `on` reads no query (Python's max() raises)",
            )),
        ];
        assert_eq!(
            errors,
            [
                "Struct can't check this monitor yet: it uses trace operators, which Struct doesn't support yet",
                "Struct can't check this monitor yet: its filter \"service.name = 'svc'\" is one Struct can't read \
                 yet",
                "Struct can't check this monitor yet: its check stopped on something Struct doesn't handle yet \
                 (the members of named set 'deprecated_models' weren't supplied)",
                "Struct can't check this monitor yet: its check stopped on something Struct doesn't handle yet (a \
                 forecast whose `on` reads no query)",
            ]
        );
        for error in &errors {
            assert_eq!(cant_check_cause(Some(error)), STRUCT, "{error}");
            assert!(counts_as_failed_check(Some(error)), "{error}");
            let error = CheckError::own(error.as_str());
            assert!(!is_retryable_query_error(&error) && !is_capacity_refusal(&error));
        }
    }
