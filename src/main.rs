use std::{env, path::Path, process::ExitCode};

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let command = (args.next(), args.next(), args.next(), args.next());
    let file = match command {
        (Some(cmd), Some(flag), Some(file), None) if cmd == "validate" && flag == "--config" => {
            file
        }
        _ => {
            eprintln!("Usage: homedatabroker validate --config FILE");
            return ExitCode::from(2);
        }
    };
    match homedatabroker::load(Path::new(&file)) {
        Ok(plan) => {
            println!(
                "Valid configuration: {} sources, {} outputs",
                plan.sources.len(),
                plan.outputs.len()
            );
            ExitCode::SUCCESS
        }
        Err(errors) => {
            for error in errors {
                eprintln!("{error}");
            }
            ExitCode::FAILURE
        }
    }
}
