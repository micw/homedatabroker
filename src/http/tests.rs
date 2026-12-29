use super::*;
use crate::measurement::{Measurement, MeasurementBatch, MetricKey, MetricName, SourceId, Value};
use crate::runtime::{health::Health, queue};
use hdb_config::{Config, Cursor, Diagnostic, Errors, yaml};
use std::time::UNIX_EPOCH;
use tokio::time::advance;

fn decode(text: &str) -> Result<OpenMetrics, Vec<Diagnostic>> {
    let mut errors = Errors::default();
    let config = OpenMetrics::decode(
        Cursor {
            file: "fixture".as_ref(),
            path: "outputs[1]".into(),
            node: &yaml::parse(text).unwrap(),
        },
        &mut errors,
    );
    Ok(errors.finish(config)?.unwrap())
}

fn output(batch: &str) -> Output {
    decode(&format!(
        "url: http://127.0.0.1/import?p=2\nmetrics: [{{source: d.p}}]\nbatch: {{{batch}}}"
    ))
    .unwrap()
    .prepare()
    .unwrap()
}

fn batch(n: usize) -> MeasurementBatch {
    MeasurementBatch {
        received_at: std::time::Instant::now(),
        measurements: vec![
            Measurement {
                key: MetricKey {
                    source: SourceId("d".into()),
                    name: MetricName("p".into()),
                    labels: Default::default()
                },
                value: Value::Integer(1),
                unit: Some("W".into()),
                timestamp: UNIX_EPOCH + Duration::from_millis(1999),
            };
            n
        ],
    }
}

#[test]
fn never_silently_change_the_http_request_target() {
    for path in ["/tenant/%2e%2e/import", "/tenant/../import", "/./x"] {
        let errors = decode(&format!(
            "url: https://example.invalid{path}\nmetrics: [{{source: d.p}}]"
        ))
        .err()
        .unwrap();
        assert_eq!(errors[0].path, "outputs[1].url");
    }
    for path in ["", "?tenant=x", "/v1/import?x=a%20b", "/a%2Fb"] {
        assert!(
            decode(&format!(
                "url: https://example.invalid{path}\nmetrics: [{{source: d.p}}]"
            ))
            .is_ok()
        );
    }
}

#[test]
fn old_yaml_defaults_partial_overrides_and_marked_errors() {
    let old = "url: https://example.invalid/import?q=a%20b\nmetrics: [{source: d.p}]";
    let config = decode(old).unwrap();
    assert_eq!(config.limits(), (1024, 4 * 1024 * 1024));
    assert_eq!(config.batch.bytes(), 256 * 1024);
    assert_eq!(config.batch.samples(), 256);
    let config = decode(&format!(
        "{old}\nqueue: {{maxBytes: 32KiB}}\nbatch: {{flushInterval: 90ms}}"
    ))
    .unwrap();
    assert_eq!(config.limits(), (1024, 32 * 1024));
    assert_eq!(config.batch.samples(), 256);
    assert_eq!(config.batch.interval(), Duration::from_millis(90));
    let errors = decode("url: https://user:secret@example.invalid/\nmetrics: [{source: d.p, name: 7x, labels: {bad-key: x}}]\nbatch: {maxSamples: 0, maxBytes: 0B, flushInterval: 9}\nqueue: {maxBatches: -3}").err().unwrap();
    assert_eq!(errors.len(), 7);
    assert!(
        errors
            .iter()
            .any(|e| e.path == "outputs[1].metrics[0].name" && e.line == 2)
    );
    assert!(!format!("{errors:?}").contains("secret"));
}

#[tokio::test]
async fn invalid_siblings_do_not_hide_valid_history() {
    let mut input = batch(6);
    let m = &mut input.measurements;
    m[0].value = Value::Integer(i64::MIN);
    m[1].value = Value::Float(f64::NAN);
    m[2].value = Value::Unsigned(u64::MAX);
    m[3].key.labels.insert("x\ny".into(), "test".into());
    m[4].key.name.0 = "p x".into();
    m[5].value = Value::Float(1.0000000000000002);
    m[5].timestamp = UNIX_EPOCH - Duration::from_millis(1);
    m[5].key.labels = [
        ("meter".into(), "a\n\"\\µ".into()),
        ("channel".into(), "01".into()),
        ("omit".into(), "\u{1c}".into()),
        ("kept".into(), "\u{a0}".into()),
    ]
    .into();
    let (tx, mut rx, stats) = queue::channel(10, 100000).unwrap();
    tx.try_send(input).unwrap();
    let c = Candidate::encode(rx.recv().await.unwrap(), 1024)
        .await
        .unwrap();
    assert_eq!(
        c.body,
        concat!(
            "p -9223372036854775808 1\n",
            "p 18446744073709551615 1\n",
            "p{channel=\"01\",kept=\"\u{a0}\",meter=\"a\\n\\\"\\\\µ\"} 1.0000000000000002 -1\n"
        )
    );
    assert_eq!(stats.snapshot().invalid_samples, 3);
    assert_eq!(stats.snapshot().in_flight_samples, 3);
}

#[tokio::test(start_paused = true)]
async fn five_deliveries_share_the_first_enqueue_deadline() {
    let worker = Health::default().register();
    let out = output("");
    let (tx, mut rx, _) = queue::channel(10, 100000).unwrap();
    let start = Instant::now();
    tx.try_send(batch(16)).unwrap();
    advance(Duration::from_millis(750)).await;
    for _ in 1..5 {
        tx.try_send(batch(16)).unwrap();
    }
    let body = out.collect(&worker, &mut rx, &mut None).await;
    assert_eq!(body.items.len(), 5);
    assert_eq!(body.text, "p 1 1\n".repeat(80));
    assert_eq!(start.elapsed(), Duration::from_secs(1));
}

#[tokio::test(start_paused = true)]
async fn lookahead_keeps_its_charge_and_whole_deliveries_are_indivisible() {
    let worker = Health::default().register();
    let out = output("maxSamples: 3, maxBytes: 24");
    let (tx, mut rx, stats) = queue::channel(10, 100000).unwrap();
    let mut next = None;
    for size in [2, 2, 4, 5, 1, 1] {
        tx.try_send(batch(size)).unwrap();
    }
    let start = Instant::now();
    let first = out.collect(&worker, &mut rx, &mut next).await;
    assert_eq!(first.samples, 2);
    assert_eq!(stats.snapshot().in_flight_samples, 4);
    assert_eq!(out.collect(&worker, &mut rx, &mut next).await.samples, 2);
    assert_eq!(out.collect(&worker, &mut rx, &mut next).await.samples, 4);
    assert_eq!(start.elapsed(), Duration::ZERO);
    advance(Duration::from_secs(45)).await;
    assert_eq!(out.collect(&worker, &mut rx, &mut next).await.samples, 2);
    assert_eq!(stats.snapshot().oversize_samples, 5);
    assert_eq!(start.elapsed(), Duration::from_secs(45));
}

#[tokio::test(start_paused = true)]
async fn byte_target_full_budget_and_eof_flush_without_waiting() {
    let worker = Health::default().register();
    let out = output("maxBytes: 12B");
    let (tx, mut rx, _) = queue::channel(3, 100000).unwrap();
    let start = Instant::now();
    tx.try_send(batch(2)).unwrap();
    let first = out.collect(&worker, &mut rx, &mut None).await;
    assert_eq!(first.text.len(), 12);
    tx.try_send(batch(1)).unwrap();
    tx.try_send(batch(2)).unwrap();
    let mut next = None;
    let second = out.collect(&worker, &mut rx, &mut next).await;
    assert_eq!(second.samples, 1);
    assert_eq!(next.as_ref().unwrap().samples, 2);
    drop(first);
    drop(second);
    drop(next);
    let (tx, mut rx, _) = queue::channel(1, 100000).unwrap();
    tx.try_send(batch(1)).unwrap();
    assert_eq!(out.collect(&worker, &mut rx, &mut None).await.samples, 1);
    let (tx, mut rx, _) = queue::channel(3, 100000).unwrap();
    tx.try_send(batch(1)).unwrap();
    drop(tx);
    assert_eq!(out.collect(&worker, &mut rx, &mut None).await.samples, 1);
    assert_eq!(start.elapsed(), Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn lost_response_retry_after_and_terminal_status_preserve_history() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = listener.local_addr().unwrap();
    let out = decode(&format!(
        "url: http://{url}/import\nmetrics: [{{source: d.p}}]\nbatch: {{maxSamples: 1}}"
    ))
    .unwrap()
    .prepare()
    .unwrap();
    let (tx, rx, stats) = queue::channel(10, 100000).unwrap();
    tx.try_send(batch(1)).unwrap();
    let mut later = batch(1);
    later.measurements[0].value = Value::Integer(2);
    tx.try_send(later).unwrap();
    drop(tx);
    let worker = tokio::spawn(out.run(Health::default().register(), rx));
    // Let real loopback I/O progress without Tokio's auto-advance skipping
    // straight from each socket wait to the request timeout.
    let clock = tokio::spawn(async {
        loop {
            advance(Duration::from_millis(5)).await;
        }
    });
    let exchanges = async {
        let mut history = vec![];
        for status in [
            "",
            "503 Busy\r\nRetry-After: 40",
            "401 Unauthorized",
            "204 No Content",
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![];
            while !request.ends_with(b" 1\n") {
                assert!(request.len() < 2048);
                request.push(socket.read_u8().await.unwrap());
            }
            history.push((Instant::now(), request));
            if !status.is_empty() {
                let response =
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        }
        worker.await.unwrap().unwrap();
        history
    };
    let history = timeout(Duration::from_secs(60), exchanges).await.unwrap();
    clock.abort();
    assert_eq!(history[0].1, history[1].1);
    assert_eq!(history[1].1, history[2].1);
    assert!(history[2].0 - history[1].0 >= Duration::from_secs(40));
    assert!(history[3].0 - history[2].0 >= Duration::from_secs(1));
    assert!(history[3].1.ends_with(b"p 2 1\n"));
    let s = stats.snapshot();
    assert_eq!((s.attempts, s.retries), (4, 2));
    assert_eq!(
        (s.unknown_samples, s.accepted_samples, s.rejected_samples),
        (1, 1, 0)
    );
}
