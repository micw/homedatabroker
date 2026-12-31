use std::io::Read;
use std::path::PathBuf;
use std::process::{self, Child, Command, ExitStatus};
use std::thread;
use std::time::{Duration, Instant};
use std::{env, fs};

const FIXTURE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/dummy-console.yaml"
));
const TIMEOUT: Duration = Duration::from_secs(8);

#[test]
fn version_does_not_need_configuration() {
    let output = Command::new(env!("CARGO_BIN_EXE_homedatabroker"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        output.stdout,
        concat!("homedatabroker ", env!("CARGO_PKG_VERSION"), "\n").as_bytes()
    );
    assert!(output.stderr.is_empty());
}

struct Run {
    dir: PathBuf,
    child: Child,
}

impl Run {
    fn start(case: &str, yaml: &str) -> Self {
        let dir = env::temp_dir().join(format!("hdb-run-{}-{case}", process::id()));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("config.yaml"), yaml).unwrap();
        // Files let us observe live output without a blocking pipe read or reader join.
        let child = Command::new(env!("CARGO_BIN_EXE_homedatabroker"))
            .current_dir(&dir)
            .env("TZ", "NPT-5:45")
            .args(["run", "--config", "config.yaml"])
            .stdout(fs::File::create(dir.join("stdout")).unwrap())
            .stderr(fs::File::create(dir.join("stderr")).unwrap())
            .spawn()
            .unwrap();
        Self { dir, child }
    }

    fn capture(&self, stream: &str) -> String {
        let mut bytes = Vec::new();
        fs::File::open(self.dir.join(stream))
            .unwrap()
            .take(65536)
            .read_to_end(&mut bytes)
            .unwrap();
        assert!(bytes.len() < 65536, "excessive {stream}");
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "run did not exit: {}",
                self.capture("stderr")
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        if self.child.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = self.child.kill();
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
                thread::sleep(Duration::from_millis(10));
            }
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[cfg(unix)]
#[test]
fn periodic_console_routes_only_selected_metrics_and_exits_cleanly_on_sigterm() {
    let mut run = Run::start("periodic", FIXTURE);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let stdout = run.capture("stdout");
        assert!(!stdout.contains("dummy.dummy2"), "{stdout}");
        assert!(
            run.child.try_wait().unwrap().is_none(),
            "early exit: {}",
            run.capture("stderr")
        );
        // Require two complete acquisitions, not just a startup sample.
        if ["dummy.dummy1", "dummy.dummy3"].iter().all(|metric| {
            stdout
                .split_inclusive('\n')
                .filter(|line| line.ends_with('\n') && line.contains(metric))
                .count()
                >= 2
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "missing periodic output: {stdout}"
        );
        thread::sleep(Duration::from_millis(20));
    }

    let signal = Command::new("kill")
        .arg("-TERM")
        .arg(run.child.id().to_string())
        .status()
        .unwrap();
    assert!(signal.success());
    assert_eq!(run.exit().code(), Some(0), "{}", run.capture("stderr"));
    let stdout = run.capture("stdout");
    assert!(!stdout.contains("dummy.dummy2"), "{stdout}");
    let stamp = stdout.split_ascii_whitespace().next().unwrap();
    assert_eq!(stamp.len(), 29, "{stamp}");
    assert!(stamp.ends_with("+05:45"), "{stamp}");
    assert!(stamp.parse::<jiff::Timestamp>().is_ok(), "{stamp}");
}

#[cfg(unix)]
#[test]
#[ignore = "exercises the real 20-second shutdown deadline"]
fn blocked_combined_output_cannot_hang_final_reporting() {
    use std::{io::Write, os::fd::OwnedFd, os::unix::net::UnixStream};
    let (mut reader, mut writer) = UnixStream::pair().unwrap();
    reader.set_read_timeout(Some(TIMEOUT)).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_homedatabroker"))
        .args(["run", "--config", "tests/fixtures/dummy-console.yaml"])
        .stdout(OwnedFd::from(writer.try_clone().unwrap()))
        .stderr(OwnedFd::from(writer.try_clone().unwrap()))
        .spawn()
        .unwrap();
    // Observe real startup, then fill the shared stdout/stderr transport before the next tick.
    let result = (|| -> std::io::Result<()> {
        reader.read_exact(&mut [0; 1])?;
        writer.set_nonblocking(true)?;
        while writer.write(&[0; 4096]).is_ok() {}
        writer.set_nonblocking(false)?;
        thread::sleep(Duration::from_secs(3));
        if !Command::new("kill")
            .arg("-TERM")
            .arg(child.id().to_string())
            .status()?
            .success()
        {
            return Err(std::io::Error::other("SIGTERM failed"));
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(24) {
            if let Some(status) = child.try_wait()? {
                if status.code() == Some(1) && start.elapsed() >= Duration::from_secs(19) {
                    return Ok(());
                }
                return Err(std::io::Error::other(format!(
                    "unexpected exit {status} after {:?}",
                    start.elapsed()
                )));
            }
            thread::sleep(Duration::from_millis(50));
        }
        Err(std::io::Error::other("shutdown exceeded deadline"))
    })();
    if child.try_wait().unwrap().is_none() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result.unwrap();
}

#[test]
fn rejects_reversed_dummy_range_before_output() {
    let yaml = FIXTURE.replace(
        "id: dummy3",
        "id: dummy3\n      minValue: 5\n      maxValue: 2",
    );
    let mut run = Run::start("range", &yaml);
    assert_eq!(run.exit().code(), Some(1));
    assert_eq!(run.capture("stdout"), "");
    assert!(!run.capture("stderr").is_empty());
}

#[test]
fn rejects_unsupported_schedule_before_output() {
    let yaml = FIXTURE.replace("*/2 * * * * *", "definitely-not-cron");
    let mut run = Run::start("schedule", &yaml);
    assert_eq!(run.exit().code(), Some(1));
    assert_eq!(run.capture("stdout"), "");
    assert!(!run.capture("stderr").is_empty());
}
