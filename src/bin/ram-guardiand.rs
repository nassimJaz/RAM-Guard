use std::process::ExitCode;

fn main() -> ExitCode {
    match ram_guardian::daemon::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ram-guardiand : {e}");
            ExitCode::FAILURE
        }
    }
}
