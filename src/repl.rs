use std::io::{self, BufRead, Write};
use std::path::Path;

use crate::command::parse_command;
use crate::error::Result;
use crate::executor::{ExecutionResult, Executor};

/// Prompt interactivo de la consola miniDB.
pub const PROMPT: &str = "minidb > ";

/// Consola interactiva (Read-Eval-Print Loop) de miniDB.
#[derive(Debug, Default)]
pub struct Repl {
    executor: Executor,
}

impl Repl {
    /// Crea una nueva sesión de consola con un ejecutor en memoria limpio.
    pub fn new() -> Self {
        Self {
            executor: Executor::new(),
        }
    }

    /// Crea una sesión de consola conectada a un archivo `.db` persistente en disco.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Ok(Self {
            executor: Executor::open(path)?,
        })
    }

    /// Ejecuta el REPL conectado a la entrada y salida estándar (`stdin`/`stdout`).
    pub fn run_stdio(&mut self) -> Result<()> {
        let stdin = io::stdin();
        let stdout = io::stdout();
        self.run(stdin.lock(), stdout.lock())
    }

    /// Ejecuta el bucle lectura-evaluación-impresión sobre cualquier par `BufRead` / `Write`.
    ///
    /// Usar traits genéricos en lugar de acoplarse a `stdin`/`stdout` permite
    /// probar sesiones completas de terminal de forma 100% determinística.
    pub fn run<R: BufRead, W: Write>(&mut self, mut reader: R, mut writer: W) -> Result<()> {
        let mut line = String::new();

        loop {
            write!(writer, "{PROMPT}")?;
            // `stdout` usa buffer por línea; sin `flush()`, el prompt no
            // aparecería antes de esperar la entrada del usuario.
            writer.flush()?;

            line.clear();
            let bytes_read = reader.read_line(&mut line)?;
            if bytes_read == 0 {
                // Fin de flujo (EOF / Ctrl+D): salir limpiamente.
                writeln!(writer)?;
                break;
            }

            let command = match parse_command(&line) {
                Ok(cmd) => cmd,
                Err(err) => {
                    writeln!(writer, "Error: {err}")?;
                    continue;
                }
            };

            match self.executor.execute(command) {
                Ok(ExecutionResult::Ok) => writeln!(writer, "OK")?,
                Ok(ExecutionResult::Value(Some(val))) => writeln!(writer, "{val}")?,
                Ok(ExecutionResult::Value(None)) => writeln!(writer, "(nil)")?,
                Ok(ExecutionResult::Deleted(_)) => writeln!(writer, "OK")?,
                Ok(ExecutionResult::NoOp) => {}
                Ok(ExecutionResult::Exit) => break,
                Err(err) => writeln!(writer, "Error: {err}")?,
            }
        }

        Ok(())
    }
}
