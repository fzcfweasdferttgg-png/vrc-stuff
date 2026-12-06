//! Command-line parsing for the helper. Pure and fully unit-tested.

/// Usage text printed to stderr on a usage error.
pub const USAGE: &str = "Usage:\n  hex-vrc-peer-capture list-processes\n  hex-vrc-peer-capture capture --pid <pid> --create-time <filetime-ticks>";

/// A parsed invocation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Command {
    /// Print the process table as one `process_list` control message.
    ListProcesses,
    /// Capture one process tree. `create_time` (raw FILETIME 100 ns ticks,
    /// exactly as reported by `list-processes`) is mandatory: the live
    /// process must have exactly this creation time, which rejects PID reuse.
    Capture { pid: u32, create_time: u64 },
}

/// Parse helper arguments (excluding the executable name).
pub fn parse(args: &[String]) -> Result<Command, String> {
    match args.first().map(String::as_str) {
        Some("list-processes") => {
            if args.len() == 1 {
                Ok(Command::ListProcesses)
            } else {
                Err("list-processes takes no arguments".to_string())
            }
        }
        Some("capture") => parse_capture(&args[1..]),
        Some(other) => Err(format!("unknown command '{other}'")),
        None => Err("missing command".to_string()),
    }
}

fn parse_capture(args: &[String]) -> Result<Command, String> {
    let mut pid = None;
    let mut create_time = None;
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        index += 1;
        let value = args
            .get(index)
            .ok_or_else(|| format!("{flag} requires a value"))?;
        index += 1;
        match flag {
            "--pid" => {
                if pid.is_some() {
                    return Err("--pid given more than once".to_string());
                }
                let parsed: u32 = value
                    .parse()
                    .map_err(|_| format!("invalid --pid '{value}'"))?;
                if parsed == 0 {
                    return Err("--pid must be greater than zero".to_string());
                }
                pid = Some(parsed);
            }
            "--create-time" => {
                if create_time.is_some() {
                    return Err("--create-time given more than once".to_string());
                }
                let parsed: u64 = value
                    .parse()
                    .map_err(|_| format!("invalid --create-time '{value}'"))?;
                create_time = Some(parsed);
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    Ok(Command::Capture {
        pid: pid.ok_or("capture requires --pid")?,
        create_time: create_time.ok_or("capture requires --create-time")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn parses_list_processes() {
        assert_eq!(
            parse(&args(&["list-processes"])),
            Ok(Command::ListProcesses)
        );
    }

    #[test]
    fn parses_capture_with_mandatory_create_time() {
        // Raw FILETIME ticks, above 2^53, must parse exactly.
        assert_eq!(
            parse(&args(&[
                "capture",
                "--pid",
                "1234",
                "--create-time",
                "133856789123456789"
            ])),
            Ok(Command::Capture {
                pid: 1234,
                create_time: 133_856_789_123_456_789
            })
        );
    }

    #[test]
    fn rejects_bad_invocations() {
        assert!(parse(&args(&[])).is_err());
        assert!(parse(&args(&["bogus"])).is_err());
        assert!(parse(&args(&["list-processes", "extra"])).is_err());
        assert!(parse(&args(&["capture"])).is_err());
        assert!(parse(&args(&["capture", "--pid"])).is_err());
        assert!(parse(&args(&["capture", "--pid", "0"])).is_err());
        assert!(parse(&args(&["capture", "--pid", "abc"])).is_err());
        assert!(parse(&args(&["capture", "--pid", "1", "--pid", "2"])).is_err());
        // --create-time is mandatory for capture.
        assert!(parse(&args(&["capture", "--pid", "1"])).is_err());
        assert!(parse(&args(&["capture", "--pid", "1", "--create-time"])).is_err());
        assert!(parse(&args(&["capture", "--pid", "1", "--create-time", "-1"])).is_err());
        assert!(parse(&args(&["capture", "--pid", "1", "--create-time", "1.5"])).is_err());
        assert!(
            parse(&args(&[
                "capture",
                "--pid",
                "1",
                "--create-time",
                "18446744073709551616"
            ]))
            .is_err()
        );
        assert!(parse(&args(&["capture", "--bogus", "1"])).is_err());
    }
}
