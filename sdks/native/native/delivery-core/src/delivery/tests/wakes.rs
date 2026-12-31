use super::*;
use crate::event_budget::Budget;
use crate::event_compact::tests::{plan, record, resource, ENCODING};
use crate::event_queue::{EventQueue, Limits, Offered, RingSource};
use crate::event_ring::{WakePoint, WakePoint::*, QUIET_SPARE};
use crate::testing::Held as _;
use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value;
use prost::Message;
use std::sync::{mpsc, Condvar};
use std::thread;
use struct_observation_codec::EncodingDefinition;

const TIMEOUT: Duration = Duration::from_secs(5);

#[test]
fn first_write_to_an_empty_waiting_ring() {
    publish_at(Waiting);
}

#[test]
fn full_just_before_arming() {
    publish_at(BeforeArm);
}

#[test]
fn full_just_after_arming() {
    publish_at(Armed);
}

#[test]
fn full_with_a_kick_pending() {
    publish_at(BeforeClear);
}

#[test]
fn full_just_after_the_keeper_clears_a_kick() {
    publish_at(Cleared);
}

fn publish_at(gate: WakePoint) {
    let first = gate == Waiting;
    let queue = EventQueue::new_compact(
        Arc::new(Budget::new(1000, 1 << 20)),
        Limits {
            record_bytes: 8192,
            batch_records: 2,
            batch_bytes: 1 << 20,
            delay: if first {
                Duration::ZERO
            } else {
                Duration::from_secs(3600)
            },
        },
        resource(),
        Arc::default(),
        crate::testing::host_reasons,
    )
    .unwrap();
    let slot = queue.register_plan(plan()).unwrap();
    let publish = |id| {
        let value = record(slot.plan(), id, 1);
        assert!(matches!(
            queue.offer_compact(&value, slot.slot(), slot.plan()),
            Offered::Handled
        ));
        assert_eq!(queue.admitted_count(), id as usize);
    };
    queue.connect_reader();
    let ring = queue.test_ring();
    let (events, steps) = mpsc::channel();
    let started = AtomicBool::new(false);
    let resume = Arc::new((Mutex::new(false), Condvar::new()));
    let pause = Arc::clone(&resume);
    ring.probe_without_timed_polls(move |point| {
        if point == Parking {
            started.store(true, Ordering::Release);
        }
        if !started.load(Ordering::Acquire) {
            return;
        }
        let _ = events.send((point, Instant::now(), thread::current().id()));
        if point == gate && !first {
            let (_ready, timeout) = pause
                .1
                .wait_timeout_while(pause.0.lock().unwrap(), TIMEOUT, |ready| !*ready)
                .unwrap();
            assert!(!timeout.timed_out());
        }
    });
    let (Parking, start, keeper) = steps.recv_timeout(TIMEOUT).unwrap() else {
        panic!("expected the keeper to park");
    };
    if !first {
        publish(1);
    }
    let receiver = Receiver::start(vec![], Reply::Status(200, None));
    let route = Route::new(&receiver.url, &[], http::COMPACT).unwrap();
    let mut delivery = Delivery::new(Arc::new(RingSource(queue.clone())), route, fast());
    delivery.senders = 1;
    delivery.set_routing(
        1,
        http::Routing::default()
            .client(Vec::new(), false, http::TEST_USER_AGENT)
            .into(),
    );
    assert_eq!(delivery.start(), 1);
    let until = |expected| {
        let end = Instant::now() + TIMEOUT;
        loop {
            let (point, at, who) = steps
                .recv_timeout(end.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("missing {expected:?}"));
            println!("{gate:?}: {point:?} at {:?}", at.duration_since(start));
            if matches!(point, BeforeClear | Cleared | Parking | Notified) {
                assert_eq!(who, keeper);
            }
            if point == expected {
                return;
            }
            assert!(!matches!(point, Kick { .. } | RecheckedDue));
            if point == Waiting {
                assert!(matches!(expected, Parking | BeforeClear | Cleared));
            }
        }
    };
    if !matches!(gate, BeforeArm | Armed) {
        until(Waiting);
        assert_eq!(queue.stats()["queued_records"], usize::from(!first));
        if !first {
            ring.wake_keeper();
            until(Kick {
                already_pending: false,
            });
        }
    }
    if !first {
        until(gate);
    }
    let before = start.elapsed();
    let n = if first { 1 } else { 2 };
    publish(n);
    println!("{gate:?}: publication in {before:?}..{:?}", start.elapsed());
    assert!(ring.written() < QUIET_SPARE / 2);
    if gate != BeforeArm {
        until(Kick {
            already_pending: gate == BeforeClear,
        });
    }
    *resume.0.lock().unwrap() = true;
    resume.1.notify_one();
    if matches!(gate, BeforeArm | Armed) {
        until(RecheckedDue);
    } else {
        until(Notified);
        if gate == Cleared {
            until(Parking);
            until(BeforeClear);
            until(Cleared);
        }
    }
    assert!(eventually(TIMEOUT, || count(&delivery, "accepted") == n as u64));
    assert_eq!(queue.stats()["outstanding_records"], 0);
    shut(&delivery);
    let requests = receiver.seen.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let ids = decoded_ids(&requests[0].body);
    println!(
        "{gate:?}: decoded {ids:?}, received at {:?}",
        requests[0].at.duration_since(start)
    );
    assert_eq!(ids, (1..=n).collect::<Vec<_>>());
}

fn decoded_ids(body: &[u8]) -> Vec<i64> {
    let mut raw = Vec::new();
    flate2::read::GzDecoder::new(body)
        .read_to_end(&mut raw)
        .unwrap();
    let definition = Arc::new(EncodingDefinition::from_json(ENCODING.as_bytes()).unwrap());
    let decoded = crate::event_compact::rebuild_batch(&raw, &|_| Some(definition.clone())).unwrap();
    let request = ExportLogsServiceRequest::decode(decoded.otlp.as_slice()).unwrap();
    request
        .resource_logs
        .iter()
        .flat_map(|r| &r.scope_logs)
        .flat_map(|s| &s.log_records)
        .map(|record| {
            let count = record.attributes.iter().find(|a| a.key == "count").unwrap();
            match count.value.as_ref().and_then(|v| v.value.as_ref()) {
                Some(Value::IntValue(v)) => *v,
                other => panic!("count is an integer: {other:?}"),
            }
        })
        .collect()
}
