use std::process::Command;

#[test]
fn help_flags_show_the_same_usage_and_value_syntax_without_a_peer() {
    let help = |arg: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_nn"))
            .arg(arg)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        String::from_utf8(output.stdout).unwrap()
    };
    let text = help("--help");
    assert_eq!(text, help("-h"));
    for label in [
        "nn [OPTIONS] HOST PORT",
        "nn -l [OPTIONS] [ADDRESS] PORT",
        "-p, --port PORT",
        "-s, --bind ADDRESS",
        "--broadcast",
        "--max-clients N",
        "-4, --ipv4",
        "-6, --ipv6",
        "-w, --timeout SEC",
        "-W, --recv-limit N",
        "-q, --quit-after SEC",
        "-v, --verbose",
        "-vv",
        "--trace[=text|hex]",
        "--stats",
        "-V, --version",
    ] {
        assert_eq!(text.matches(label).count(), 1, "{label}");
    }
    assert!(!text.contains("--nyan"));
    assert!(!text.contains("--ssl"));
    for label in [
        "--tls",
        "--cert FILE",
        "--key FILE",
        "--ca FILE",
        "--server-name NAME",
        "--alpn PROTOCOL",
    ] {
        assert_eq!(text.contains(label), cfg!(feature = "tls"), "{label}");
    }
    assert!(text.lines().all(|line| line.len() <= 80));
}

#[test]
fn tls_arguments_fail_closed_before_connecting() {
    for args in [
        "--ssl",
        "--tls=false",
        "--tls -u",
        "--ca ca.pem",
        "--cert a --key b",
        "--tls -l",
        "--tls -l --cert a",
        "--tls -l --key b",
        "--tls --key b",
        "--tls --cert a",
        "--tls --ca a --ca b",
        "--tls --alpn=",
        "--tls --alpn --stats",
        "--tls --alpn h2 --alpn h3",
        "--tls --server-name=",
        "--tls --server-name -z",
        "--tls -l --cert a --key b --ca root",
        "--tls -l --cert a --key b --server-name name",
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_nn"))
            .args(args.split_ascii_whitespace())
            .args(["127.0.0.1", "0"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args}");
        assert!(output.stdout.is_empty());
    }
}

#[cfg(not(feature = "tls"))]
#[test]
fn disabled_tls_explains_how_to_enable_it() {
    let output = Command::new(env!("CARGO_BIN_EXE_nn"))
        .args(["--tls", "127.0.0.1", "443"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("--features tls")
    );
}

#[test]
fn version_flags_print_version_and_cat_on_one_line() {
    let expected = concat!("netnyan v", env!("CARGO_PKG_VERSION"), " =^..^=\n");
    for flag in ["-V", "--version"] {
        let output = Command::new(env!("CARGO_BIN_EXE_nn"))
            .arg(flag)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    }
}

#[test]
fn usage_and_address_errors_are_distinct_and_only_on_stderr() {
    for (args, code) in [
        (&["-lz", "0"][..], 2),
        (&["--nyan"], 2),
        (&["-uz", "127.0.0.1", "12345"], 2),
        (&["-uW0", "127.0.0.1", "12345"], 2),
        (&["--trace=", "127.0.0.1", "1"], 2),
        (&["--trace=json", "127.0.0.1", "1"], 2),
        (&["--trace", "--trace=hex", "127.0.0.1", "1"], 2),
        (&["--help=short"], 2),
        (&["--verbose=2", "host", "80"], 2),
        (&["--ipv4=true", "host", "80"], 2),
        (&["--ipv6=", "host", "80"], 2),
        (&["--ipv4", "--ipv6", "host", "80"], 2),
        (&["-4", "--ipv6", "host", "80"], 2),
        (&["-V=1"], 2),
        (&["-n", "-l", "--bind", "--verbose", "0"], 2),
        (&["--timeout", "--help"], 2),
        (&["host", "65536"], 2),
        (&["-n", "localhost", "80"], 1),
        (&["-4", "::1", "80"], 1),
        (&["--ipv4", "::1", "80"], 1),
        (&["--ipv6", "-n", "127.0.0.1", "80"], 1),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_nn"))
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{args:?}");
        assert!(output.stdout.is_empty());
        let err = String::from_utf8(output.stderr).unwrap();
        assert!(err.starts_with("nn: "), "{err}");
        assert_eq!(err.contains("Try 'nn --help'"), code == 2, "{err}");
    }
}

#[test]
fn debug_reports_resolution_failures_before_attempting_a_connection() {
    let output = Command::new(env!("CARGO_BIN_EXE_nn"))
        .args(["-vvn", "--ipv6", "127.0.0.1", "80"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(log.contains("Could not resolve \"127.0.0.1\""));
    assert!(log.contains("no matching address"));
    assert!(!log.contains("Connecting"));
}

#[test]
fn invalid_arguments_are_escaped_in_diagnostics() {
    for arg in ["-\x1b", "--unknown\noption", "--trace=\nformat"] {
        let output = Command::new(env!("CARGO_BIN_EXE_nn"))
            .arg(arg)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        let err = String::from_utf8(output.stderr).unwrap();
        assert!(!err.contains('\x1b'));
        assert_eq!(err.lines().count(), 2, "{err}");
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_arguments_report_a_usage_error() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let output = Command::new(env!("CARGO_BIN_EXE_nn"))
        .arg(OsStr::from_bytes(b"-\xff"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8(output.stderr).unwrap().contains("UTF-8"));
}
