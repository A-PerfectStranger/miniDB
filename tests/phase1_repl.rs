use std::io::{Cursor, Write};
use std::process::{Command, Stdio};

use minidb::repl::Repl;

fn run_session(script: &str) -> String {
    let mut repl = Repl::new();
    let input = Cursor::new(script.as_bytes());
    let mut output = Vec::new();
    repl.run(input, &mut output)
        .expect("el REPL no debería fallar con entrada en memoria");
    String::from_utf8(output).expect("la salida debe ser UTF-8 válido")
}

#[test]
fn repl_handles_basic_phase1_transcript() {
    let script = "\
SET nombre Andres
GET nombre
DELETE nombre
GET nombre
EXIT
";
    let output = run_session(script);
    let expected = "\
minidb > OK
minidb > Andres
minidb > OK
minidb > (nil)
minidb > ";
    assert_eq!(output, expected);
}

#[test]
fn repl_supports_overwrite_spaces_and_case_insensitive_commands() {
    let script = "\
set saludo Hola Mundo desde miniDB
get saludo
SET saludo Nuevo valor
GET saludo
delete saludo
delete saludo
exit
";
    let output = run_session(script);
    let expected = "\
minidb > OK
minidb > Hola Mundo desde miniDB
minidb > OK
minidb > Nuevo valor
minidb > OK
minidb > OK
minidb > ";
    assert_eq!(output, expected);
}

#[test]
fn repl_recovers_from_errors_and_ignores_blank_lines() {
    let script = concat!(
        "\n",
        "   \n",
        "SET sin_valor\n",
        "GET\n",
        "DELETE a b\n",
        "UNKNOWN comando\n",
        "SET clave ok\n",
        "GET clave\n",
        "EXIT\n",
    );
    let output = run_session(script);
    assert!(output.starts_with("minidb > minidb > minidb > Error:"));
    assert!(output.contains("Error: error de sintaxis: uso: SET <clave> <valor>"));
    assert!(output.contains("Error: error de sintaxis: uso: GET <clave>"));
    assert!(
        output.contains("Error: error de sintaxis: uso: DELETE <clave> (demasiados argumentos)")
    );
    assert!(output.contains("Error: comando desconocido: 'UNKNOWN'"));
    assert!(output.contains("minidb > ok\n"));
}

#[test]
fn repl_exits_cleanly_on_eof() {
    let script = "SET x 42\nGET x\n";
    let output = run_session(script);
    let expected = "\
minidb > OK
minidb > 42
minidb > 
";
    assert_eq!(output, expected);
}

#[test]
fn compiled_binary_runs_interactive_session_over_stdio() {
    let bin = env!("CARGO_BIN_EXE_minidb");
    let mut child = Command::new(bin)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("debería iniciar el binario minidb");

    {
        let stdin = child.stdin.as_mut().expect("stdin debe estar disponible");
        stdin
            .write_all(b"SET nombre Andres\nGET nombre\nDELETE nombre\nEXIT\n")
            .expect("debería escribir en stdin");
    }

    let output = child
        .wait_with_output()
        .expect("debería esperar a que termine minidb");

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("stdout UTF-8");
    assert_eq!(
        stdout,
        "minidb > OK\nminidb > Andres\nminidb > OK\nminidb > "
    );
}
