//! Native non-destructive receipt fixture for the Windows refusal test.
use std::fs::OpenOptions;
use std::io::Write;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    assert!(args == ["receipt"] || args == ["receipt", "hold"]);
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .open("verifier-was-run")
        .expect("fresh synthetic workspace")
        .write_all(b"native checker ran")
        .expect("write local marker");
    // Only the independent control launch uses this bounded delay.
    if args.len() == 2 {
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    ExitCode::from(17)
}
