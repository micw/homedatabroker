use homedatabroker::{Plan, runtime};
use std::{env, path::Path, process::ExitCode};

#[cfg(unix)]
async fn run(plan: Plan, address: Option<std::net::SocketAddr>) -> Result<String, String> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
    runtime::run_with_probes(
        plan,
        async move {
            tokio::select! {
                _ = term.recv() => (),
                _ = interrupt.recv() => (),
            }
        },
        address,
    )
    .await
}

#[cfg(windows)]
async fn run(plan: Plan, address: Option<std::net::SocketAddr>) -> Result<String, String> {
    let mut interrupt = tokio::signal::windows::ctrl_c().map_err(|e| e.to_string())?;
    runtime::run_with_probes(
        plan,
        async move {
            interrupt.recv().await;
        },
        address,
    )
    .await
}

// A log collector may have stopped reading both descriptors (2>&1). Never let
// the diagnostic about a missed shutdown deadline itself hang the process.
fn report(text: String) {
    use std::{io::Write, sync::mpsc, thread, time::Duration};
    if text.is_empty() {
        return;
    }
    let (done, wait) = mpsc::channel();
    let _ = thread::Builder::new()
        .name("final-report".into())
        .spawn(move || {
            let _ = writeln!(std::io::stderr(), "{}", text.trim_end());
            let _ = done.send(());
        });
    let _ = wait.recv_timeout(Duration::from_millis(100));
}

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    if args.len() == 1 && env::args_os().nth(1).is_some_and(|arg| arg == "--version") {
        println!("homedatabroker {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    let usage = || {
        eprintln!(
            "Usage: homedatabroker --version | validate --config FILE | run --config FILE [--health-listen IP:PORT]"
        );
        ExitCode::from(2)
    };
    let (Some(cmd), Some(flag), Some(file)) = (args.next(), args.next(), args.next()) else {
        return usage();
    };
    if !(cmd == "validate" || cmd == "run") || flag != "--config" {
        return usage();
    }
    let address = match (args.next(), args.next(), args.next()) {
        (None, None, None) => None,
        (Some(flag), Some(address), None) if cmd == "run" && flag == "--health-listen" => {
            let Some(addr) = address.to_str().and_then(|s| s.parse().ok()) else {
                return usage();
            };
            Some(addr)
        }
        _ => return usage(),
    };
    let plan = match homedatabroker::load(Path::new(&file)) {
        Ok(plan) => plan,
        Err(errors) => {
            for error in errors {
                eprintln!("{error}");
            }
            return ExitCode::FAILURE;
        }
    };
    if cmd == "validate" {
        println!(
            "Valid configuration: {} sources, {} outputs",
            plan.sources.len(),
            plan.outputs.len()
        );
        return ExitCode::SUCCESS;
    }
    match runtime::block_on(run(plan, address)).unwrap_or_else(|e| Err(e.to_string())) {
        Ok(summary) => {
            report(summary);
            ExitCode::SUCCESS
        }
        Err(reason) => {
            report(format!("Broker failed: {reason}"));
            ExitCode::FAILURE
        }
    }
}
