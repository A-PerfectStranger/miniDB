use std::process::ExitCode;

use minidb::repl::Repl;

fn main() -> ExitCode {
    let mut repl = Repl::new();
    if let Err(err) = repl.run_stdio() {
        eprintln!("Error fatal: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
