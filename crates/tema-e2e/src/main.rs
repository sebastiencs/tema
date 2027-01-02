mod cli;
mod ipc;
mod oracle;
mod runner;
mod suites;
mod wayland;

use std::process::ExitCode;

use {
    cli::{CliArgs, CliParse, USAGE},
    ipc::{install_signal_handlers, is_interrupted, IpcClient, WorkspaceGuard},
    runner::{compute_exit_code, format_table, run_tests, select_tests},
    suites::SuiteContext,
    wayland::WaylandTestClient,
};

fn main() -> ExitCode {
    let args = match CliArgs::parse() {
        Ok(CliParse::Help) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(CliParse::Args(args)) => args,
        Err(err) => {
            eprintln!("tema-e2e: {err}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    if args.list {
        let all_tests = suites::all_tests();
        let selected = select_tests(&all_tests, &args);
        for t in &selected {
            println!("{}: {}", t.suite, t.name);
        }
        return ExitCode::SUCCESS;
    }

    if let Err(err) = install_signal_handlers() {
        eprintln!("tema-e2e: {err:#}");
        return ExitCode::from(2);
    }

    let mut ipc = match IpcClient::connect() {
        Ok(client) => client,
        Err(err) => {
            eprintln!("tema-e2e: {err:#}");
            return ExitCode::from(2);
        }
    };

    let _system_info = match ipc.system_info() {
        Ok(info) => info,
        Err(err) => {
            eprintln!("tema-e2e: failed to query system info: {err:#}");
            return ExitCode::from(2);
        }
    };
    let _peer_pid = ipc.peer_pid();

    let workspace_guard = match WorkspaceGuard::enter(&mut ipc, args.output.as_deref()) {
        Ok(guard) => guard,
        Err(err) => {
            eprintln!("tema-e2e: {err:#}");
            return ExitCode::from(2);
        }
    };
    let target_output = workspace_guard.target_output().to_string();

    let mut wl = match WaylandTestClient::connect() {
        Ok(client) => client,
        Err(err) => {
            eprintln!("tema-e2e: {err:#}");
            return ExitCode::from(2);
        }
    };

    let all_tests = suites::all_tests();
    let selected = select_tests(&all_tests, &args);
    let mut ctx = SuiteContext {
        ipc: &mut ipc,
        wl: &mut wl,
        target_output,
        config_path: args.config_path.clone(),
        artifacts_dir: args.artifacts_dir.clone(),
    };
    let results = run_tests(&selected, &mut ctx, is_interrupted);

    if args.json {
        match serde_json::to_string_pretty(&results) {
            Ok(json) => println!("{json}"),
            Err(err) => {
                eprintln!("tema-e2e: failed to serialize JSON output: {err}");
                return ExitCode::from(1);
            }
        }
    } else {
        print!("{}", format_table(&results));
    }

    ExitCode::from(compute_exit_code(&results))
}
