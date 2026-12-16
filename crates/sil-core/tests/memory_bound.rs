//! Checking a mask mustn't take memory in proportion to its size. This counts live allocations in
//! its own test binary, so nothing else in the crate's tests can disturb the count.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use sil_core::{
    check_document, compile_definition, compile_document, parse, prepare_definition, Runtime,
};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// Safety: every call goes straight to the system allocator with the same arguments. The counters
// don't affect what's allocated.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        PEAK.fetch_max(live, Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        System.dealloc(pointer, layout);
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn a_mask_takes_memory_for_one_observation_not_all_of_them() {
    let definition = r#"{"target":{"module":"acme.checkout","symbol":"checkout"},
        "at":{"event":"enter"},"when":{"eq":[{"field":"region"},"us"]},
        "capture":{"region":{"read":"args['region']","type":"string"}},
        "emit":{"event":{"name":"checkout.entered","attributes":{"region":{"field":"region"}}}}}"#;
    let version = format!(r#"{{"definition":{definition}}}"#);
    let versions = [version.as_str(); 4].join(",");
    let observations: Vec<_> = (0..4_000)
        .map(|index| format!(r#"{{"id":"o{index}","description":"d","versions":[{versions}]}}"#))
        .collect();
    let document = format!(
        r#"{{"version":"0.1.0","runtime":"python","observations":[{}]}}"#,
        observations.join(",")
    );
    drop(observations);
    assert!(document.len() > 4 * 1024 * 1024, "{}", document.len());

    PEAK.store(LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
    let before = LIVE.load(Ordering::Relaxed);
    let mut seen = 0;
    let result = check_document(document.as_bytes(), |_, _| seen += 1);
    let peak = PEAK.load(Ordering::Relaxed) - before;

    assert_eq!(result, Ok(4_000));
    assert_eq!(seen, 4_000);
    // The schema loads once, and one observation is small. The whole document as a tree would take
    // several times the document's size, so this fails clearly if the tree comes back.
    assert!(peak < 1024 * 1024, "peak of {peak} live bytes");

    // Compiling hands over each observation and lets go of it. Only the index across observations
    // grows: about 80 bytes for each of these 4,000, with hash map growth on top.
    PEAK.store(LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
    let before = LIVE.load(Ordering::Relaxed);
    let mut compiled = 0;
    let result = compile_document(document.as_bytes(), |_| compiled += 1);
    let peak = PEAK.load(Ordering::Relaxed) - before;
    assert_eq!(result, Ok(4_000));
    assert_eq!(compiled, 4_000);
    assert!(peak < 1024 * 1024, "peak of {peak} live bytes compiling");

    // With `runtime` written last, the compiler first skims the whole mask for it. The skim builds
    // nothing, so the mask still streams in the same memory.
    let end = document.len() - 2;
    assert_eq!(&document[end..], "]}");
    let runtime_last =
        document[..end].replacen(r#""runtime":"python","#, "", 1) + r#"],"runtime":"python"}"#;
    PEAK.store(LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
    let before = LIVE.load(Ordering::Relaxed);
    let started = std::time::Instant::now();
    let mut compiled = 0;
    let result = compile_document(runtime_last.as_bytes(), |_| compiled += 1);
    let peak = PEAK.load(Ordering::Relaxed) - before;
    eprintln!(
        "runtime last: {} bytes compiled in {:?}, peak {peak} live bytes",
        runtime_last.len(),
        started.elapsed()
    );
    assert_eq!(result, Ok(4_000));
    assert_eq!(compiled, 4_000);
    assert!(
        peak < 1024 * 1024,
        "peak of {peak} live bytes compiling runtime last"
    );

    // A document full of problems has to stay bounded too, because only so many get reported. This
    // is in the same test because a second one could run at the same time and disturb the count.
    let bad = vec![r#"{"id":"a"}"#; 500_000].join(",");
    let document = format!(r#"{{"observations":[{bad}]}}"#);
    drop(bad);
    PEAK.store(LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
    let before = LIVE.load(Ordering::Relaxed);
    let result = check_document(document.as_bytes(), |_, _| {});
    let peak = PEAK.load(Ordering::Relaxed) - before;
    assert!(result.is_err());
    assert!(
        peak < 1024 * 1024,
        "peak of {peak} live bytes when refusing"
    );

    prepared_signatures_are_bounded(64);
}

fn prepared_signatures_are_bounded(count: usize) {
    let long = "a".repeat(16_000);
    let target = format!(r#""target":{{"module":"{long}","symbol":"{long}"}}"#);
    let metric =
        format!(r#"{{"type":"counter","name":"{long}","unit":"{long}","value":{{"field":"n"}}}}"#);
    for (kind, definition) in [
        (
            "event",
            format!(r#"{{{target},"at":{{"event":"enter"}},"emit":{{"event":{{"name":"e"}}}}}}"#),
        ),
        (
            "span",
            format!(
                r#"{{{target},"start":{{"at":{{"event":"enter"}}}},"end":{{"events":["return","unwind"]}},"emit":{{"span":{{"name":"s","kind":"internal","parent":"current"}}}}}}"#
            ),
        ),
        (
            "metric",
            format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},"capture":{{"n":{{"read":{{"literal":1}},"type":"int"}}}},"emit":{{"metrics":[{metric}]}}}}"#
            ),
        ),
    ] {
        let artifact = compile_definition(&parse(definition.as_bytes()).unwrap(), Runtime::Python)
            .unwrap()
            .new_artifact()
            .unwrap()
            .to_value()
            .to_json();
        let prepared = prepare_definition(artifact.as_bytes()).unwrap();
        let before = LIVE.load(Ordering::Relaxed);
        let retained = vec![prepared; count];
        let bytes = LIVE.load(Ordering::Relaxed) - before;
        println!("{kind}: {count} prepared definitions retain {bytes} bytes");
        assert!(
            bytes < count * 1024,
            "{kind} retains {bytes} bytes for {count} signatures"
        );
        drop(retained);
    }
}

/// A local capacity measurement, kept separate from the cheap default regression.
#[test]
#[ignore = "explicit publication capacity measurement"]
fn publication_signature_capacity_measurement() {
    prepared_signatures_are_bounded(10_000);
}
