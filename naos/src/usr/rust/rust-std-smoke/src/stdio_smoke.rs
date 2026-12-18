use std::io::{self, IsTerminal, Read, Write};
use std::process::ExitCode;

fn result(message: &[u8], passed: bool) -> ExitCode {
    unsafe { naos_sys::_s_log(message.as_ptr()) };
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(&message[..message.len() - 1]);
    let _ = stdout.write_all(b"\n");
    let _ = stdout.flush();
    if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn detail(message: String) {
    if let Ok(native) = std::ffi::CString::new(message.as_bytes()) {
        unsafe { naos_sys::_s_log(native.as_ptr().cast()) };
    }
    let _ = writeln!(io::stdout(), "{message}");
}

pub fn run(mode: &str) -> ExitCode {
    if servicekit::naos_runtime::init_cli().is_err() {
        return result(b"stdio smoke: init failed\0", false);
    }
    let passed = match mode {
        "command" => {
            use std::process::{Command, Stdio};
            let output = Command::new("/bin/sh")
                .args(["-c", "echo $VALUE; echo err >&2"])
                .env("VALUE", "child")
                .current_dir("/etc")
                .output();
            detail(format!("stdio command output: {output:?}"));
            let pipes_ok = output.is_ok_and(|output| {
                output.status.success() && output.stdout == b"child\n" && output.stderr == b"err\n"
            });
            let status = Command::new("/bin/sh")
                .args(["-c", "echo discard; exit 7"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            detail(format!("stdio command null status: {status:?}"));
            let status_ok = status.is_ok_and(|status| status.code() == Some(7));
            pipes_ok && status_ok
        }
        "copy" => {
            let mut bytes = Vec::new();
            !io::stdin().is_terminal()
                && !io::stdout().is_terminal()
                && io::stdin().read_to_end(&mut bytes).is_ok()
                && bytes == b"hello\n"
        }
        "terminal" => io::stdin().is_terminal() && io::stdout().is_terminal(),
        "closed-input" => io::stdin()
            .read(&mut [0])
            .is_err_and(|error| error.raw_os_error() == Some(-9)),
        "closed-output" => io::stdout()
            .write_all(b"x\n")
            .and_then(|_| io::stdout().flush())
            .is_err_and(|error| error.raw_os_error() == Some(-9)),
        "broken-pipe" => {
            let bytes = [b'x'; 8192];
            let mut stdout = io::stdout().lock();
            loop {
                match stdout.write_all(&bytes).and_then(|_| stdout.flush()) {
                    Ok(()) => {}
                    Err(error) => break error.kind() == io::ErrorKind::BrokenPipe,
                }
            }
        }
        _ => false,
    };
    if passed {
        result(b"stdio smoke: pass\0", true)
    } else {
        result(b"stdio smoke: fail\0", false)
    }
}
