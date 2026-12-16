//! Linux packager stand-in: record wrapper modes, emit private output, fail.

use std::env;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::ExitCode;

fn main() -> io::Result<ExitCode> {
    let mut modes = fs::File::create(env::var_os("MODES").expect("mode report path"))?;
    for path in env::args_os().skip(3) {
        let parent = Path::new(&path).parent().expect("wrapper");
        writeln!(
            modes,
            "{:o}",
            fs::metadata(parent)?.permissions().mode() & 0o7777
        )?;
    }
    writeln!(io::stdout(), "private")?;
    writeln!(io::stderr(), "private")?;
    Ok(ExitCode::from(37))
}
