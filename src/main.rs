use homedatabroker::{Plan, runtime};
use std::{env, path::Path, process::ExitCode};

#[cfg(unix)]
async fn run(plan: Plan) -> Result<(), String> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
    let mut interrupt = signal(SignalKind::interrupt()).map_err(|e| e.to_string())?;
    runtime::run(plan, async move {
        tokio::select! {
            _ = term.recv() => (),
            _ = interrupt.recv() => (),
        }
    })
    .await
}

#[cfg(not(unix))]
async fn run(plan: Plan) -> Result<(), String> {
    runtime::run(plan, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let command = (args.next(), args.next(), args.next(), args.next());
    let (cmd, file) = match command {
        (Some(cmd), Some(flag), Some(file), None)
            if (cmd == "validate" || cmd == "run") && flag == "--config" =>
        {
            (cmd, file)
        }
        _ => {
            eprintln!("Usage: homedatabroker <validate|run> --config FILE");
            return ExitCode::from(2);
        }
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
    match runtime::block_on(run(plan)).unwrap_or_else(|e| Err(e.to_string())) {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            eprintln!("Broker failed: {reason}");
            ExitCode::FAILURE
        }
    }
}
