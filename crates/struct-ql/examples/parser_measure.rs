//! Measure end-to-end parse costs, including constructing and dropping the AST.
//! Run in release mode. Each worker records individual call durations.
use std::hint::black_box;
use std::sync::Barrier;
use std::time::Instant;
use struct_ql::parse::{
    filter_variables, omit_filter_predicates, parse_filter, parse_having, parse_trace_operator,
};
use struct_ql::{Parser, TextParser};

fn measure(name: &str, workers: usize, n: usize, run: impl Fn(usize) + Sync) {
    for i in 0..n.min(40) {
        run(i);
    }
    let barrier = Barrier::new(workers + 1);
    let (mut times, elapsed) = std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..workers {
            handles.push(scope.spawn(|| {
                let mut samples = Vec::with_capacity(n);
                barrier.wait();
                for i in 0..n {
                    let t = Instant::now();
                    run(i);
                    samples.push(t.elapsed().as_nanos());
                }
                samples
            }));
        }
        let start = Instant::now();
        barrier.wait();
        let mut times = Vec::new();
        for handle in handles {
            times.extend(handle.join().expect("worker failed"));
        }
        (times, start.elapsed().as_secs_f64())
    });
    times.sort_unstable();
    println!(
        "{name} {} {} {:.0}",
        times[times.len() / 2],
        times[times.len() * 95 / 100],
        times.len() as f64 / elapsed
    );
}

fn main() {
    let filter = "service.name = 'checkout' AND http.response.status_code >= 500";
    let having = "sum(bytes) / count() > 100 AND p95(duration) >= 400";
    let dashboard = "service.name = $svc AND env IN $env";
    let long = vec!["http.response.status_code >= 400"; 120].join(" OR ");
    let parser = TextParser::new();
    println!("scenario p50_ns p95_ns throughput_per_second");
    measure("filter", 1, 5000, |_| {
        black_box(parse_filter(black_box(filter))).unwrap();
    });
    measure("having", 1, 5000, |_| {
        black_box(parse_having(black_box(having))).unwrap();
    });
    measure("trace", 1, 5000, |_| {
        black_box(parse_trace_operator(black_box("A -> B && C"))).unwrap();
    });
    measure("variables", 1, 2000, |_| {
        black_box(filter_variables(black_box(dashboard))).unwrap();
    });
    measure("omit", 1, 2000, |_| {
        black_box(omit_filter_predicates(black_box(dashboard), &[15])).unwrap();
    });
    measure("invalid", 1, 2000, |_| {
        assert!(black_box(parse_filter(black_box("service.name ="))).is_err());
    });
    measure("long", 1, 100, |_| {
        black_box(parse_filter(black_box(&long))).unwrap();
    });
    measure("cache", 1, 40000, |_| {
        black_box(parser.filter(black_box(filter))).unwrap();
    });
    measure("parallel", 4, 2500, |_| {
        black_box(parse_filter(black_box(filter))).unwrap();
    });
    let inputs: Vec<_> = (0..6000)
        .map(|i| format!("{filter} AND shard = {i}"))
        .collect();
    measure("mixed", 4, inputs.len(), |i| {
        black_box(parser.filter(black_box(&inputs[i]))).unwrap();
    });
}
