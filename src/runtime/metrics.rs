//! Process-local operational metrics. Only numeric plan positions and fixed labels
//! enter the exposition. Never retain a sender, connection, or measurement here.
use super::queue;
use std::{
    fmt::Write,
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, Default)]
struct Counts {
    measurements: u64,
    messages: u64,
    connected: bool,
    sessions_failed: u64,
    polls_failed: u64,
    auth_failed: u64,
    missing: u64,
    overflow: u64,
    reconnects: u64,
    decode: u64,
    expansion: u64,
    projection: u64,
}

#[derive(Default, Clone)]
pub(crate) struct Source(Arc<Mutex<Counts>>);

impl Source {
    fn counts(&self) -> std::sync::MutexGuard<'_, Counts> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn measurements(&self, n: usize) {
        let mut c = self.counts();
        c.measurements = c.measurements.saturating_add(n as u64);
    }

    pub(crate) fn message(&self) {
        let mut c = self.counts();
        c.messages = c.messages.saturating_add(1);
    }

    pub(crate) fn packet(&self, decode_error: bool, expansion_error: bool) {
        let mut c = self.counts();
        c.decode = c.decode.saturating_add(u64::from(decode_error));
        c.expansion = c.expansion.saturating_add(u64::from(expansion_error));
    }

    pub(crate) fn rejected_push(&self, auth: bool) {
        let mut c = self.counts();
        let counter = if auth {
            &mut c.auth_failed
        } else {
            &mut c.decode
        };
        *counter = counter.saturating_add(1);
    }

    pub(crate) fn projection_failed(&self) {
        let mut c = self.counts();
        c.projection = c.projection.saturating_add(1);
    }

    pub(crate) fn reconnect(&self) {
        let mut c = self.counts();
        c.reconnects = c.reconnects.saturating_add(1);
    }

    pub(crate) fn unavailable(&self, overflow: bool) {
        let mut c = self.counts();
        let count = if overflow {
            &mut c.overflow
        } else {
            &mut c.missing
        };
        *count = count.saturating_add(1);
    }

    pub(crate) fn poll_failed(&self) {
        let mut c = self.counts();
        c.polls_failed = c.polls_failed.saturating_add(1);
    }

    pub(crate) fn session_failed(&self) {
        let mut c = self.counts();
        c.sessions_failed = c.sessions_failed.saturating_add(1);
    }

    pub(crate) fn subscribed(&self) {
        self.counts().connected = true;
    }
    pub(crate) fn disconnected(&self) {
        self.counts().connected = false;
    }

    #[cfg(test)]
    pub(crate) fn decode_errors(&self) -> u64 {
        self.counts().decode
    }

    #[cfg(test)]
    pub(crate) fn connected(&self) -> bool {
        self.counts().connected
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Aggregation,
    Dummy,
    Ecowitt,
    Mqtt,
    Modbus,
    #[cfg(target_os = "linux")]
    Serial,
}
impl Kind {
    fn connected_source(self) -> bool {
        match self {
            Self::Mqtt => true,
            #[cfg(target_os = "linux")]
            Self::Serial => true,
            _ => false,
        }
    }
}

#[derive(Clone)]
pub(super) enum Counters {
    Console(queue::Stats),
    Http(queue::Stats),
    Mqtt(crate::mqtt::latest::Stats),
    State(crate::mqtt::state::Stats),
    Forward(crate::mqtt::forward_transport::Stats),
}
impl Counters {
    pub(super) fn telemetry(&self) -> (queue::Snapshot, std::time::Duration) {
        match self {
            Self::Console(s) | Self::Http(s) => s.telemetry(),
            Self::Mqtt(s) => s.telemetry(),
            Self::State(s) => s.telemetry(),
            Self::Forward(s) => s.telemetry(),
        }
    }
}

#[derive(Default)]
pub(super) struct Metrics {
    sources: Vec<(Kind, Source)>,
    outputs: Vec<Counters>,
}

impl Metrics {
    pub(super) fn source(&mut self, kind: Kind) -> Source {
        let counters = Source::default();
        self.sources.push((kind, counters.clone()));
        counters
    }

    pub(super) fn output(&mut self, stats: Counters) {
        self.outputs.push(stats);
    }

    pub(super) fn render(&self) -> String {
        let sources: Vec<_> = self
            .sources
            .iter()
            .map(|(kind, s)| (*kind, *s.counts()))
            .collect();
        let outputs: Vec<_> = self
            .outputs
            .iter()
            .map(|s| (matches!(s, Counters::Http(_)), s.telemetry()))
            .collect();
        let mut text = String::new();
        header(
            &mut text,
            "hdb_source_measurements_total",
            "counter",
            "Mapped measurements before routing.",
        );
        for (i, (_, c)) in sources.iter().enumerate() {
            let _ = writeln!(
                text,
                "hdb_source_measurements_total{{source=\"{i}\"}} {}",
                c.measurements
            );
        }
        if self
            .outputs
            .iter()
            .any(|o| matches!(o, Counters::Forward(_)))
        {
            header(
                &mut text,
                "hdb_source_messages_total",
                "counter",
                "Accepted MQTT message mappings before fan-out.",
            );
            for (i, (kind, c)) in sources.iter().enumerate() {
                if *kind == Kind::Mqtt {
                    let _ = writeln!(
                        text,
                        "hdb_source_messages_total{{source=\"{i}\"}} {}",
                        c.messages
                    );
                }
            }
        }
        header(
            &mut text,
            "hdb_source_connected",
            "gauge",
            "MQTT subscriptions acknowledged or serial port open.",
        );
        for (i, (kind, c)) in sources.iter().enumerate() {
            if kind.connected_source() {
                let _ = writeln!(
                    text,
                    "hdb_source_connected{{source=\"{i}\"}} {}",
                    u8::from(c.connected)
                );
            }
        }
        header(
            &mut text,
            "hdb_source_reconnects_total",
            "counter",
            "MQTT or serial connection attempts after the first.",
        );
        for (i, (kind, c)) in sources.iter().enumerate() {
            if kind.connected_source() {
                let _ = writeln!(
                    text,
                    "hdb_source_reconnects_total{{source=\"{i}\"}} {}",
                    c.reconnects
                );
            }
        }
        header(
            &mut text,
            "hdb_source_errors_total",
            "counter",
            "Failed polls, sessions or affected acquisitions per reason.",
        );
        for (i, (kind, c)) in sources.iter().enumerate() {
            if *kind == Kind::Modbus {
                let _ = writeln!(
                    text,
                    "hdb_source_errors_total{{source=\"{i}\",reason=\"poll\"}} {}",
                    c.polls_failed
                );
            }
            if *kind == Kind::Ecowitt {
                for (reason, n) in [
                    ("auth", c.auth_failed),
                    ("decode", c.decode),
                    ("projection", c.projection),
                ] {
                    let _ = writeln!(
                        text,
                        "hdb_source_errors_total{{source=\"{i}\",reason=\"{reason}\"}} {n}"
                    );
                }
            }
            if !kind.connected_source() {
                continue;
            }
            for (reason, n) in [
                ("session", c.sessions_failed),
                ("decode", c.decode),
                ("expansion", c.expansion),
                ("projection", c.projection),
            ] {
                let _ = writeln!(
                    text,
                    "hdb_source_errors_total{{source=\"{i}\",reason=\"{reason}\"}} {n}"
                );
            }
        }
        if sources.iter().any(|(kind, _)| *kind == Kind::Aggregation) {
            header(
                &mut text,
                "hdb_aggregation_unavailable_total",
                "counter",
                "Scheduled results unavailable by reason.",
            );
            for (i, (kind, c)) in sources.iter().enumerate() {
                if *kind == Kind::Aggregation {
                    for (reason, n) in [("missing", c.missing), ("overflow", c.overflow)] {
                        let _ = writeln!(
                            text,
                            "hdb_aggregation_unavailable_total{{source=\"{i}\",reason=\"{reason}\"}} {n}"
                        );
                    }
                }
            }
        }
        if self.outputs.iter().any(|o| {
            matches!(
                o,
                Counters::Mqtt(_) | Counters::State(_) | Counters::Forward(_)
            )
        }) {
            header(
                &mut text,
                "hdb_output_connected",
                "gauge",
                "MQTT output session acknowledged by broker.",
            );
            for (i, (_, (s, _))) in outputs.iter().enumerate() {
                if matches!(
                    self.outputs[i],
                    Counters::Mqtt(_) | Counters::State(_) | Counters::Forward(_)
                ) {
                    let _ = writeln!(
                        text,
                        "hdb_output_connected{{output=\"{i}\"}} {}",
                        u8::from(s.mqtt_connected)
                    );
                }
            }
        }
        let mut output_family = |name: &str,
                                 kind: &str,
                                 help: &str,
                                 http_only: bool,
                                 get: fn(&queue::Snapshot) -> u64| {
            header(&mut text, name, kind, help);
            for (i, (http, (s, _))) in outputs.iter().enumerate() {
                if *http || !http_only {
                    let _ = writeln!(text, "{name}{{output=\"{i}\"}} {}", get(s));
                }
            }
        };
        output_family(
            "hdb_output_queue_batches",
            "gauge",
            "Outstanding deliveries including in-flight work.",
            false,
            |s| (s.queued_batches + s.in_flight_batches) as u64,
        );
        output_family(
            "hdb_output_queue_bytes",
            "gauge",
            "Estimated bytes charged including in-flight work.",
            false,
            |s| s.pending_bytes as u64,
        );
        output_family(
            "hdb_output_dropped_batches_total",
            "counter",
            "Deliveries refused at queue admission.",
            false,
            |s| s.dropped_batches,
        );
        output_family(
            "hdb_output_requests_total",
            "counter",
            "HTTP attempts including retries.",
            true,
            |s| s.attempts,
        );
        output_family(
            "hdb_output_retries_total",
            "counter",
            "HTTP retries started.",
            true,
            |s| s.retries,
        );
        header(
            &mut text,
            "hdb_output_queue_oldest_seconds",
            "gauge",
            "Age of oldest outstanding delivery, zero when empty.",
        );
        for (i, (_, (_, age))) in outputs.iter().enumerate() {
            let _ = writeln!(
                text,
                "hdb_output_queue_oldest_seconds{{output=\"{i}\"}} {}",
                age.as_secs_f64()
            );
        }
        header(
            &mut text,
            "hdb_output_measurements_total",
            "counter",
            "Measurements by final local outcome.",
        );
        for (i, (_, (s, _))) in outputs.iter().enumerate() {
            for (result, n) in [
                ("accepted", s.accepted_samples),
                ("dropped", s.dropped_samples),
                ("invalid", s.invalid_samples),
                ("oversize", s.oversize_samples),
                ("rejected", s.rejected_samples),
                ("unsent", s.unsent_samples),
                ("unknown", s.unknown_samples),
            ]
            .into_iter()
            .chain(
                [
                    ("superseded", s.superseded_samples),
                    ("expired", s.expired_samples),
                ]
                .into_iter()
                .filter(|_| matches!(self.outputs[i], Counters::Mqtt(_) | Counters::Forward(_))),
            ) {
                let _ = writeln!(
                    text,
                    "hdb_output_measurements_total{{output=\"{i}\",result=\"{result}\"}} {n}"
                );
            }
        }
        text
    }
}

#[test]
fn mixed_plan_indices_and_categories_are_stable_across_scrapes() {
    let mut metrics = Metrics::default();
    let dummy = metrics.source(Kind::Dummy);
    let mqtt = metrics.source(Kind::Mqtt);
    dummy.measurements(3);
    mqtt.measurements(2);
    mqtt.packet(true, true);
    mqtt.projection_failed();
    mqtt.session_failed();
    mqtt.reconnect();
    mqtt.subscribed();
    for http in [false, true] {
        let (_, _, stats) = queue::channel(10, 1024).unwrap();
        metrics.output(if http {
            Counters::Http(stats)
        } else {
            Counters::Console(stats)
        });
    }
    let text = metrics.render();
    assert_eq!(text, metrics.render());
    for expected in [
        r#"hdb_source_measurements_total{source="0"} 3"#,
        r#"hdb_source_measurements_total{source="1"} 2"#,
        r#"hdb_source_connected{source="1"} 1"#,
        r#"hdb_source_reconnects_total{source="1"} 1"#,
        r#"hdb_output_requests_total{output="1"} 0"#,
        r#"hdb_output_queue_bytes{output="0"} 0"#,
    ] {
        assert!(text.lines().any(|line| line == expected), "{expected}");
    }
    assert!(!text.contains(r#"hdb_source_connected{source="0"}"#));
    assert!(!text.contains(r#"hdb_output_requests_total{output="0"}"#));
    assert_eq!(
        text.lines()
            .filter(|l| l.starts_with("hdb_source_errors_total{") && l.ends_with(" 1"))
            .count(),
        4
    );
}

fn header(text: &mut String, name: &str, kind: &str, help: &str) {
    let _ = writeln!(text, "# HELP {name} {help}\n# TYPE {name} {kind}");
}
