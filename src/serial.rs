//! Linux SML push meters. Open and bounded poll waits run off the executor.
use crate::{
    Component,
    measurement::{Measurement, MeasurementBatch, MetricKey, MetricName, SourceId},
    runtime::{WorkerResult, health::Worker, metrics, notice},
    sml,
};
use hdb_config::{Config, Cursor, Errors};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{self, FlockOperation, Mode, OFlags},
    termios::{self, ControlModes, InputModes, OptionalActions, SpecialCodeIndex},
};
use std::{
    io,
    os::fd::OwnedFd,
    path::Path,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use tokio::time;

#[derive(Config)]
pub struct Serial {
    connection: Connection,
}
impl Serial {
    pub(crate) fn port(&self) -> &Path {
        Path::new(&self.connection.port.0)
    }
}
#[derive(Config, Clone)]
struct Connection {
    port: Port,
    #[config(default = Baud(9600))]
    baud: Baud,
}
#[derive(Clone)]
struct Port(String);
#[derive(Clone)]
struct Baud(u32);
impl Config for Port {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let path = c.scalar(errors)?;
        if !Path::new(path).is_absolute() || path.contains('\0') || path.len() > 4095 {
            c.error(
                errors,
                "expected an absolute serial device path of at most 4095 bytes",
            );
            return None;
        }
        Some(Self(path.into()))
    }
}
impl Config for Baud {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        match c.scalar(errors)?.parse() {
            Ok(n @ 1..=4_000_000) => Some(Self(n)),
            _ => {
                c.error(errors, "expected a baud rate from 1 to 4000000");
                None
            }
        }
    }
}

struct Tty(Arc<OwnedFd>);
impl Drop for Tty {
    fn drop(&mut self) {
        let _ = termios::ioctl_tiocnxcl(&*self.0);
        let _ = fs::flock(&*self.0, FlockOperation::Unlock);
    }
}
impl Connection {
    fn open(self) -> io::Result<Tty> {
        let fd = fs::open(
            self.port.0,
            OFlags::RDONLY | OFlags::NOCTTY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let mut settings = termios::tcgetattr(&fd)?;
        fs::flock(&fd, FlockOperation::NonBlockingLockExclusive)?;
        termios::ioctl_tiocexcl(&fd)?;
        let tty = Tty(Arc::new(fd));
        settings.make_raw();
        settings
            .input_modes
            .remove(InputModes::IXOFF | InputModes::IXANY | InputModes::INPCK | InputModes::IGNPAR);
        settings
            .control_modes
            .remove(ControlModes::CSTOPB | ControlModes::CRTSCTS);
        settings
            .control_modes
            .insert(ControlModes::CREAD | ControlModes::CLOCAL);
        settings.special_codes[SpecialCodeIndex::VMIN] = 1;
        settings.special_codes[SpecialCodeIndex::VTIME] = 0;
        settings.set_speed(self.baud.0)?;
        termios::tcsetattr(&*tty.0, OptionalActions::Now, &settings)?;
        Ok(tty)
    }
}
struct Connected<'a>(&'a metrics::Source);
impl Drop for Connected<'_> {
    fn drop(&mut self) {
        self.0.disconnected();
    }
}

pub(crate) async fn run(
    source: Component<Serial>,
    worker: Worker,
    stats: metrics::Source,
    emit: impl Fn(MeasurementBatch) -> WorkerResult,
) -> WorkerResult {
    let mut retry = false;
    let mut next_notice = Instant::now();
    loop {
        worker.checkpoint();
        if retry {
            stats.reconnect();
        }
        let config = source.config.connection.clone();
        let port = tokio::task::spawn_blocking(move || config.open())
            .await
            .map_err(|_| "serial setup task failed")?;
        if let Ok(port) = port {
            stats.subscribed();
            let _connected = Connected(&stats);
            read_frames(&port, &source.id, &worker, &stats, &emit).await?;
        }
        stats.session_failed();
        if Instant::now() >= next_notice {
            notice("WARN serial SML unavailable; reconnecting".into());
            next_notice = Instant::now() + Duration::from_secs(30);
        }
        retry = true;
        time::sleep(Duration::from_secs(1)).await;
    }
}

// SML escape words are four-byte aligned only *within* a frame. A lost
// byte can leave the decoder blind to every subsequent aligned start.
// Track one candidate per alignment, lazily allocating alternatives only
// after a possible start inside an unfinished telegram. Never discard an
// in-progress frame just because its data contains an unaligned marker.
#[derive(Default)]
struct Stream {
    recent: u64,
    alignment: usize,
    active: [bool; 4],
    candidates: [Option<sml_kit::Decoder<Vec<u8>>>; 4],
}

impl Stream {
    fn push(&mut self, byte: u8, stats: &metrics::Source) -> Option<Vec<sml::Reading>> {
        const START: [u8; 8] = [27, 27, 27, 27, 1, 1, 1, 1];
        self.recent = (self.recent << 8) | u64::from(byte);
        self.alignment = (self.alignment + 1) % 4;
        for (index, slot) in self.candidates.iter_mut().enumerate() {
            if !self.active[index] {
                continue;
            }
            let Some(decoder) = slot else { continue };
            match decoder.push(byte) {
                Ok(None) => (),
                Ok(Some(frame)) => {
                    let rows = sml::readings(frame);
                    if rows.is_some() {
                        if self.active.iter().filter(|&&a| a).count() > 1 {
                            stats.packet(true, false);
                        }
                        self.active.fill(false);
                        self.recent = 0;
                        return rows;
                    }
                    self.active[index] = false;
                    stats.packet(true, false);
                }
                Err(error) => {
                    // UnexpectedStart has already synchronized to the new frame.
                    self.active[index] = matches!(error, sml_kit::Error::UnexpectedStart);
                    stats.packet(true, false);
                }
            }
        }
        if self.recent == u64::from_be_bytes(START) && !self.active[self.alignment] {
            let decoder = self.candidates[self.alignment]
                .get_or_insert_with(|| sml_kit::Decoder::new(vec![0; sml::MAX_PACKET]));
            decoder.reset();
            decoder.push_slice(&START, |_| {});
            self.active[self.alignment] = true;
        }
        None
    }
}

async fn read_frames(
    port: &Tty,
    id: &str,
    worker: &Worker,
    stats: &metrics::Source,
    emit: &impl Fn(MeasurementBatch) -> WorkerResult,
) -> WorkerResult {
    let mut stream = Stream::default();
    let mut bytes = [0u8; 1024];
    loop {
        worker.checkpoint();
        let n = match rustix::io::read(&*port.0, &mut bytes[..]) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(rustix::io::Errno::INTR) => continue,
            Err(rustix::io::Errno::AGAIN) => {
                // The blocking pool only waits. It cannot consume data or keep
                // producers alive after cancellation. Tty owns both locks.
                let fd = port.0.clone();
                let wait = tokio::task::spawn_blocking(move || {
                    let mut events = [PollFd::new(&*fd, PollFlags::IN)];
                    poll(
                        &mut events,
                        Some(&Timespec {
                            tv_sec: 1,
                            tv_nsec: 0,
                        }),
                    )
                })
                .await
                .map_err(|_| "serial wait task failed")?;
                match wait {
                    Ok(_) | Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => return Ok(()),
                }
            }
            Err(_) => return Ok(()),
        };
        for &byte in &bytes[..n] {
            let Some(rows) = stream.push(byte, stats) else {
                continue;
            };
            if rows.is_empty() {
                continue;
            }
            let received_at = Instant::now();
            let timestamp = SystemTime::now();
            let measurements = rows
                .into_iter()
                .map(|r| Measurement {
                    key: MetricKey {
                        source: SourceId(id.into()),
                        name: MetricName(r.name),
                        labels: Default::default(),
                    },
                    value: r.value,
                    unit: (!r.unit.is_empty()).then_some(r.unit),
                    timestamp,
                })
                .collect();
            let batch = MeasurementBatch {
                received_at,
                measurements,
            };
            stats.measurements(batch.measurements.len());
            emit(batch)?;
        }
        tokio::task::yield_now().await;
    }
}
