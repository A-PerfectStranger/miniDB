use std::env;
use std::io;
use std::path::Path;
use std::process::ExitCode;

use minidb::executor::Executor;
use minidb::repl::{Repl, write_execution_result};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();

    match args.as_slice() {
        // Modo interactivo en memoria: `minidb`
        [] => run_repl(Repl::new()),

        // Archivo `.sql` directo en memoria: `minidb script.sql`
        [arg] if is_sql_path(arg) => run_script(None, arg),

        // Modo interactivo persistente: `minidb database.db`
        [db_path] => match Repl::open(db_path) {
            Ok(repl) => run_repl(repl),
            Err(err) => {
                eprintln!("Error al abrir '{db_path}': {err}");
                ExitCode::FAILURE
            }
        },

        // Script en memoria con bandera explícita: `minidb -f script.sql`
        [flag, script_path] if flag == "-f" || flag == "--file" => run_script(None, script_path),

        // Script sobre base de datos persistente: `minidb database.db script.sql`
        [db_path, script_path] if is_sql_path(script_path) => {
            run_script(Some(db_path), script_path)
        }

        // Script sobre base de datos persistente con bandera: `minidb database.db -f script.sql`
        [db_path, flag, script_path] if flag == "-f" || flag == "--file" => {
            run_script(Some(db_path), script_path)
        }

        _ => {
            eprintln!("Uso:");
            eprintln!("  minidb [archivo.db]                  Abre la consola interactiva");
            eprintln!("  minidb [archivo.db] <script.sql>     Ejecuta un archivo .sql");
            eprintln!("  minidb [archivo.db] -f <script.sql>  Ejecuta un archivo .sql");
            ExitCode::FAILURE
        }
    }
}

fn is_sql_path(arg: &str) -> bool {
    Path::new(arg)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("sql"))
}

fn run_repl(mut repl: Repl) -> ExitCode {
    if let Err(err) = repl.run_stdio() {
        eprintln!("Error fatal: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run_script(db_path: Option<&str>, script_path: &str) -> ExitCode {
    let mut executor = match db_path {
        Some(path) => match Executor::open(path) {
            Ok(exec) => exec,
            Err(err) => {
                eprintln!("Error al abrir '{path}': {err}");
                return ExitCode::FAILURE;
            }
        },
        None => Executor::new(),
    };

    let results = match executor.execute_sql_file(script_path) {
        Ok(res) => res,
        Err(err) => {
            eprintln!("Error ejecutando '{script_path}': {err}");
            return ExitCode::FAILURE;
        }
    };

    let stdout = io::stdout();
    let mut out = stdout.lock();
    for res in results {
        if let Err(err) = write_execution_result(&mut out, Ok(res)) {
            eprintln!("Error de salida: {err}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}
