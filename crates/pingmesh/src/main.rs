use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let sub = args.next();
    let rest: Vec<_> = args.collect();
    match sub.as_ref().and_then(|s| s.to_str()) {
        Some("agent") => pingmesh_agent::cli_main(rest),
        Some("controller") => pingmesh_controller::cli_main(rest),
        _ => {
            eprintln!("usage: pingmesh <agent|controller> ...");
            ExitCode::from(2)
        }
    }
}
