use std::env;
use std::process::ExitCode;

use minidb::repl::Repl;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();

    let mut repl = match args.as_slice() {
        [] => Repl::new(),
        [path] => match Repl::open(path) {
            Ok(repl) => repl,
            Err(err) => {
                eprintln!("Error al abrir '{path}': {err}");
                return ExitCode::FAILURE;
            }
        },
        _ => {
            eprintln!("Uso: minidb [archivo.db]");
            return ExitCode::FAILURE;
        }
    };

    if let Err(err) = repl.run_stdio() {
        eprintln!("Error fatal: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
