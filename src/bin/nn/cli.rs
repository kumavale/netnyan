mod options;

use std::collections::HashSet;
use std::fmt::Display;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::num::{NonZeroU32, NonZeroUsize};
use std::time::Duration;

use crate::trace::Format;
use netnyan::{AddressFamily, BroadcastServer};
pub use options::write_help;
use options::{Action, Flag, Parameter};

#[derive(Debug, PartialEq)]
pub enum Command {
    Help,
    Version,
    Run(Config),
}

#[derive(Debug, PartialEq)]
pub struct Config {
    pub mode: Mode,
    pub broadcast: Option<usize>,
    pub tls: Option<Tls>,
    pub udp: bool,
    pub recv_limit: Option<NonZeroUsize>,
    pub host: String,
    pub port: u16,
    pub family: AddressFamily,
    pub numeric: bool,
    pub verbosity: Verbosity,
    pub trace: Option<Format>,
    pub stats: bool,
    pub detach: bool,
    pub crlf: bool,
    pub shutdown: bool,
    pub quit_after_eof: Option<Duration>,
    pub timeout: Option<Duration>,
}

#[derive(Debug, PartialEq)]
pub enum Mode {
    Connect { zero: bool },
    Listen { keep: bool },
}

#[derive(Debug, PartialEq)]
pub enum Tls {
    Client {
        name: String,
        ca: Option<String>,
        alpn: Option<String>,
    },
    Server {
        cert: String,
        key: String,
        alpn: Option<String>,
    },
}

#[derive(Default, PartialEq)]
struct TlsArgs<'a> {
    cert: Option<&'a str>,
    key: Option<&'a str>,
    ca: Option<&'a str>,
    server_name: Option<&'a str>,
    alpn: Option<&'a str>,
}

impl TlsArgs<'_> {
    fn finish(
        self,
        enabled: bool,
        udp: bool,
        mode: &Mode,
        host: &str,
    ) -> Result<Option<Tls>, String> {
        if !enabled {
            if self != Self::default() {
                return Err("TLS options require --tls".into());
            }
            return Ok(None);
        }
        if !cfg!(feature = "tls") {
            return Err("TLS support is disabled. Rebuild with --features tls".into());
        }
        if udp {
            return Err("cannot combine --tls and -u".into());
        }
        if self
            .alpn
            .is_some_and(|p| p.len() > 255 || !p.bytes().all(|b| b.is_ascii_graphic()))
        {
            return Err("--alpn requires 1 to 255 printable ASCII bytes without spaces".into());
        }
        let alpn = self.alpn.map(str::to_owned);
        Ok(Some(match mode {
            Mode::Connect { .. } => {
                if self.cert.is_some() || self.key.is_some() {
                    return Err("--cert and --key require --tls -l".into());
                }
                let name = self.server_name.unwrap_or(host);
                if name.contains(char::is_whitespace) || name.contains(char::is_control) {
                    return Err(format!("invalid TLS server name: {name:?}"));
                }
                Tls::Client {
                    name: name.to_owned(),
                    ca: self.ca.map(str::to_owned),
                    alpn,
                }
            }
            Mode::Listen { .. } => {
                if self.ca.is_some() || self.server_name.is_some() {
                    return Err("--ca and --server-name are client options".into());
                }
                let (Some(cert), Some(key)) = (self.cert, self.key) else {
                    return Err("--tls -l requires both --cert and --key".into());
                };
                Tls::Server {
                    cert: cert.to_owned(),
                    key: key.to_owned(),
                    alpn,
                }
            }
        }))
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Verbosity {
    #[default]
    Quiet,
    Info,
    Debug,
}

impl Config {
    pub fn verbose(&self) -> bool {
        self.verbosity != Verbosity::Quiet
    }

    pub fn addresses(&self) -> io::Result<Vec<SocketAddr>> {
        if self.numeric {
            let ip = self.host.parse::<IpAddr>().map_err(|_| {
                io::Error::new(ErrorKind::InvalidInput, "-n requires a numeric IP address")
            })?;
            self.family.resolve((ip, self.port))
        } else {
            self.family.resolve((self.host.as_str(), self.port))
        }
    }
}

fn port(value: &str) -> Result<u16, String> {
    value
        .parse()
        .map_err(|_| format!("invalid port: {value:?} (expected 0..=65535)"))
}

fn listen_address<'a>(
    positional: &[&'a str],
    bind: Option<&'a str>,
    listen_port: Option<u16>,
    ipv6: bool,
) -> Result<(&'a str, u16), String> {
    let (host, port) = match (listen_port, positional) {
        (None, [p]) => (None, port(p)?),
        (None, [host, p]) => (Some(*host), port(p)?),
        (Some(p), []) => (None, p),
        (Some(p), [host]) => (Some(*host), p),
        _ => return Err("expected -l [ADDRESS] PORT or -l [-s ADDRESS] -p PORT".into()),
    };
    if bind.is_some() && host.is_some() {
        return Err("specify the listen address only once".into());
    }
    let default = if ipv6 { "::" } else { "0.0.0.0" };
    Ok((bind.or(host).unwrap_or(default), port))
}

// Keep syntax handling separate from checks that depend on the entire command.
#[derive(Default)]
struct Arguments<'a> {
    positional: Vec<&'a str>,
    tls: TlsArgs<'a>,
    flags: HashSet<Flag>,
    verbosity: Verbosity,
    bind: Option<&'a str>,
    listen_port: Option<u16>,
    timeout: Option<Duration>,
    quit_after_eof: Option<Duration>,
    recv_limit: Option<NonZeroUsize>,
    max_clients: Option<NonZeroUsize>,
    trace: Option<Format>,
}

fn set_once<T>(slot: &mut Option<T>, name: impl Display, value: T) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate {name}"));
    }
    *slot = Some(value);
    Ok(())
}

impl<'a> Arguments<'a> {
    fn set_value(
        &mut self,
        param: Parameter,
        name: impl Display,
        value: &'a str,
    ) -> Result<(), String> {
        match param {
            Parameter::Cert => set_once(&mut self.tls.cert, name, value),
            Parameter::Key => set_once(&mut self.tls.key, name, value),
            Parameter::Ca => set_once(&mut self.tls.ca, name, value),
            Parameter::ServerName => set_once(&mut self.tls.server_name, name, value),
            Parameter::Alpn => set_once(&mut self.tls.alpn, name, value),
            Parameter::Port => set_once(&mut self.listen_port, name, port(value)?),
            Parameter::Bind => set_once(&mut self.bind, name, value),
            Parameter::MaxClients => {
                let limit = value
                    .parse()
                    .map_err(|_| format!("{name} requires a positive client count"))?;
                set_once(&mut self.max_clients, name, limit)
            }
            Parameter::Timeout => {
                let secs = value
                    .parse::<NonZeroU32>()
                    .map_err(|_| format!("{name} requires a positive whole number of seconds"))?;
                set_once(
                    &mut self.timeout,
                    name,
                    Duration::from_secs(secs.get().into()),
                )
            }
            Parameter::QuitAfter => {
                let secs = value.parse::<u32>().map_err(|_| {
                    format!("{name} requires a nonnegative whole number of seconds")
                })?;
                set_once(
                    &mut self.quit_after_eof,
                    name,
                    Duration::from_secs(secs.into()),
                )
            }
            Parameter::RecvLimit => {
                let count = value
                    .parse()
                    .map_err(|_| format!("{name} requires a positive datagram count"))?;
                set_once(&mut self.recv_limit, name, count)
            }
        }
    }

    fn apply(
        &mut self,
        action: Action,
        name: impl Display,
        attached: Option<&'a str>,
        args: &mut impl Iterator<Item = &'a str>,
    ) -> Result<Option<Command>, String> {
        match action {
            Action::Required(param) => {
                let value = attached
                    .or_else(|| args.next())
                    .filter(|v| param.looks_like_value(v))
                    .ok_or_else(|| format!("{name} requires a value ({})", param.metavar()))?;
                self.set_value(param, name, value)?;
            }
            Action::Trace => {
                // An optional format must be attached. The next word can be a host.
                let format = match attached {
                    None | Some("text") => Format::Text,
                    Some("hex") => Format::Hex,
                    Some(value) => {
                        return Err(format!(
                            "invalid --trace format: {value:?} (expected text or hex)"
                        ));
                    }
                };
                set_once(&mut self.trace, name, format)?;
            }
            _ if attached.is_some() => return Err(format!("{name} does not take a value")),
            Action::Switch(flag) => {
                self.flags.insert(flag);
            }
            Action::Verbose => {
                self.verbosity = match self.verbosity {
                    Verbosity::Quiet => Verbosity::Info,
                    Verbosity::Info | Verbosity::Debug => Verbosity::Debug,
                };
            }
            Action::Help => return Ok(Some(Command::Help)),
            Action::Version => return Ok(Some(Command::Version)),
        }
        Ok(None)
    }

    fn finish(self) -> Result<Config, String> {
        let has = |flag| self.flags.contains(&flag);
        let udp = has(Flag::Udp);
        let zero = has(Flag::Zero);
        let keep = has(Flag::KeepOpen);
        let detach = has(Flag::Detach);
        let broadcast = if has(Flag::Broadcast) {
            if !has(Flag::Listen) || udp {
                return Err("--broadcast requires a TCP listener (-l)".into());
            }
            Some(
                self.max_clients
                    .map_or(BroadcastServer::DEFAULT_MAX_CLIENTS, NonZeroUsize::get),
            )
        } else if self.max_clients.is_some() {
            return Err("--max-clients requires --broadcast".into());
        } else {
            None
        };
        if udp && zero {
            return Err("cannot combine -u and -z: UDP has no connection handshake".into());
        }
        if !udp && self.recv_limit.is_some() {
            return Err("-W requires -u".into());
        }
        if self.quit_after_eof.is_some() && (detach || zero || (udp && keep)) {
            return Err("-q requires stdin and cannot be combined with -d, -z or -ulk".into());
        }
        let family = match (has(Flag::Ipv4), has(Flag::Ipv6)) {
            (true, true) => return Err("cannot combine -4 and -6".into()),
            (true, false) => AddressFamily::V4,
            (false, true) => AddressFamily::V6,
            _ => AddressFamily::Any,
        };

        let (mode, host, port) = if has(Flag::Listen) {
            if zero {
                return Err("cannot combine -l and -z".into());
            }
            let (host, port) = listen_address(
                &self.positional,
                self.bind,
                self.listen_port,
                family == AddressFamily::V6,
            )?;
            (Mode::Listen { keep }, host, port)
        } else {
            if keep || self.listen_port.is_some() || self.bind.is_some() {
                return Err("-k, -p and -s require -l".into());
            }
            let [host, p] = self.positional.as_slice() else {
                return Err("expected HOST PORT".into());
            };
            (Mode::Connect { zero }, *host, port(p)?)
        };
        if host.is_empty() {
            return Err("empty address".into());
        }
        if host.contains(char::is_whitespace) || host.contains(char::is_control) {
            return Err(format!("invalid address: {host:?}"));
        }
        Ok(Config {
            tls: self.tls.finish(has(Flag::Tls), udp, &mode, host)?,
            mode,
            broadcast,
            udp,
            recv_limit: self.recv_limit,
            host: host.to_owned(),
            port,
            family,
            numeric: has(Flag::Numeric),
            verbosity: self.verbosity,
            trace: self.trace,
            stats: has(Flag::Stats),
            detach,
            crlf: has(Flag::Crlf),
            shutdown: has(Flag::Shutdown),
            quit_after_eof: self.quit_after_eof,
            timeout: self.timeout,
        })
    }
}

pub fn parse<'a>(args: impl IntoIterator<Item = &'a str>) -> Result<Command, String> {
    let mut args = args.into_iter();
    let mut parsed = Arguments::default();
    while let Some(arg) = args.next() {
        if arg == "--" {
            parsed.positional.extend(args);
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            let action = options::long(name).ok_or_else(|| format!("unknown option: {arg:?}"))?;
            if let Some(cmd) = parsed.apply(action, format_args!("--{name}"), value, &mut args)? {
                return Ok(cmd);
            }
        } else if let Some(short) = arg.strip_prefix('-').filter(|s| !s.is_empty()) {
            let mut chars = short.chars();
            while let Some(flag) = chars.next() {
                let action = options::short(flag)
                    .ok_or_else(|| format!("unknown option: -{}", flag.escape_debug()))?;
                // In a group such as -lvw3, a value consumes the rest of the group.
                let rest = chars.as_str();
                let value = match action {
                    Action::Required(param) if rest.starts_with('=') => {
                        return Err(format!("use -{flag} {} without '='", param.metavar()));
                    }
                    Action::Required(_) => (!rest.is_empty()).then_some(rest),
                    _ => rest.strip_prefix('='),
                };
                if let Some(cmd) =
                    parsed.apply(action, format_args!("-{flag}"), value, &mut args)?
                {
                    return Ok(cmd);
                }
                if value.is_some() {
                    break;
                }
            }
        } else {
            parsed.positional.push(arg);
        }
    }
    parsed.finish().map(Command::Run)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(args: &str) -> Config {
        let Command::Run(config) = parse(args.split_ascii_whitespace()).unwrap() else {
            panic!("expected a connection command");
        };
        config
    }

    #[test]
    fn broadcast_limits_apply_only_to_concurrent_tcp_listeners() {
        assert_eq!(config("-l --broadcast 0").broadcast, Some(32));
        assert_eq!(
            config("-lk --max-clients=4 --broadcast 0").broadcast,
            Some(4)
        );
        assert_eq!(config("-lk 0").broadcast, None);
        for args in [
            "--broadcast host 1",
            "-lu --broadcast 0",
            "-lz --broadcast 0",
            "-l --broadcast -W1 0",
            "-l --max-clients 2 0",
            "-l --broadcast=yes 0",
            "-l --broadcast --max-clients=0 0",
            "-l --broadcast --max-clients=-1 0",
            "-l --broadcast --max-clients 1 --max-clients 2 0",
            "-l --broadcast --max-clients 18446744073709551616 0",
            "-l --broadcast 0 --max-clients",
        ] {
            assert!(parse(args.split_ascii_whitespace()).is_err(), "{args}");
        }
    }

    #[test]
    fn listen_defaults_match_nc() {
        let listen = config("-lp 22222");
        assert_eq!(listen.mode, Mode::Listen { keep: false });
        assert_eq!(listen.host, "0.0.0.0");
        assert_eq!(listen.port, 22222);
        assert_eq!(listen, config("-l 22222"));
        assert_eq!(listen, config("--listen --port=22222"));
        assert_eq!(config("-6l 0").host, "::");
        assert_eq!(config("--ipv6 -l 0"), config("-6l 0"));
        assert_eq!(config("--ipv4 -l 0"), config("-4l 0"));
    }

    #[test]
    fn grouped_options_and_positional_address_match_long_form() {
        let config1 = config("-lk4vp0 127.0.0.1");
        let config2 = config("--listen --keep-open --bind=127.0.0.1 --verbose --ipv4 --port 0");
        assert_eq!(config1, config2);
        assert_eq!(config1.mode, Mode::Listen { keep: true });
        assert_eq!(config1.family, AddressFamily::V4);
    }

    #[test]
    fn client_supports_timeout_zero_io_and_end_of_options() {
        let client = config("-zw3 -- localhost 443");
        assert_eq!(client.mode, Mode::Connect { zero: true });
        assert_eq!(client.timeout, Some(Duration::from_secs(3)));
        assert_eq!(client, config("--zero --timeout=3 localhost 443"));
    }

    #[test]
    fn udp_supports_grouped_flags_and_datagram_limits() {
        let udp = config("-ulknW2 -p 0");
        assert!(udp.udp);
        assert_eq!(udp.recv_limit.unwrap().get(), 2);
        assert_eq!(
            udp,
            config("--udp --listen --keep-open -n --recv-limit=2 0")
        );
        assert!(!config("localhost 80").udp);
    }

    #[test]
    fn crlf_and_eof_delay_support_short_and_long_forms() {
        let client = config("-Cq0 localhost 80");
        assert!(client.crlf);
        assert_eq!(client.quit_after_eof, Some(Duration::ZERO));
        assert_eq!(client, config("--crlf --quit-after=0 localhost 80"));
        assert_eq!(config("-ulq 1 0"), config("-ul --quit-after 1 0"));
        assert_eq!(config("-l 0").quit_after_eof, None);
    }

    #[test]
    fn aliases_and_attached_values_are_equivalent() {
        let grouped = config("-6ulkvnCdW3 -w5 -s::1 -p65535 --stats --trace=hex");
        let long = config(
            "--udp --listen --keep-open --verbose --ipv6 -n --crlf -d --recv-limit=3 \
             --timeout 5 --bind ::1 --port=65535 --stats --trace=hex",
        );
        assert_eq!(grouped, long);
        assert_eq!(long.port, u16::MAX);
        assert_eq!(long.trace, Some(Format::Hex));
        assert!(long.stats && long.detach && long.numeric && long.crlf);
    }

    #[test]
    fn verbosity_counts_short_and_long_options_and_stops_at_debug() {
        assert_eq!(config("host 42").verbosity, Verbosity::Quiet);
        assert_eq!(config("host --verbose 42").verbosity, Verbosity::Info);
        let debug = config("-vv host 42");
        assert_eq!(debug.verbosity, Verbosity::Debug);
        assert_eq!(debug, config("-v host --verbose 42"));
        assert_eq!(debug, config("--verbose --verbose host 42"));
        assert_eq!(debug, config("-vvv host 42"));
        assert!(debug.trace.is_none() && !debug.stats);
    }

    #[test]
    fn trace_never_consumes_the_next_argument() {
        let text = config("--trace hex 80");
        assert_eq!(text.host, "hex");
        assert_eq!(text.trace, Some(Format::Text));
        assert_eq!(text, config("hex 80 --trace=text"));
        let literal = config("-- --help 80");
        assert_eq!(literal.host, "--help");
        assert_eq!(literal.trace, None);
    }

    #[test]
    fn aliases_share_the_same_value_slot() {
        for args in [
            "-lp0 --port=1",
            "--bind=::1 -ls::1 1",
            "host 80 -w1 --timeout 2",
            "--quit-after 0 -q0 host 80",
            "-uW2 --recv-limit=3 host 80",
            "--trace=text --trace=hex host 80",
        ] {
            let err = parse(args.split_ascii_whitespace()).unwrap_err();
            assert!(err.contains("duplicate"), "{args}: {err}");
        }
    }

    #[test]
    fn validate_numeric_boundaries() {
        let c = config("-w4294967295 -q0 host 65535");
        assert_eq!(c.timeout, Some(Duration::from_secs(u32::MAX.into())));
        assert_eq!(c.quit_after_eof, Some(Duration::ZERO));
        for args in ["-w -1", "-w-1", "--timeout=-1", "-q -1", "-W -1"] {
            let err = parse(args.split_ascii_whitespace()).unwrap_err();
            assert!(
                err.contains("positive") || err.contains("nonnegative"),
                "{err}"
            );
        }
        for args in [
            "host 65536",
            "-lp65536",
            "-w4294967296 host 80",
            "--quit-after=4294967296 host 80",
            "-u --recv-limit=18446744073709551616 host 80",
        ] {
            assert!(parse(args.split_ascii_whitespace()).is_err(), "{args}");
        }
    }

    #[test]
    fn reject_missing_values_before_flags_and_explicit_empty_arguments() {
        for name in ["-p", "--bind", "-q", "--recv-limit", "--timeout"] {
            for next in ["", "--", "-v", "--help"] {
                let err = parse([name, next, "1234"]).unwrap_err();
                assert!(err.contains(name) && err.contains("requires"), "{err}");
            }
        }
        assert!(parse(["", "80"]).is_err());
        assert!(parse(["-l", "-s", "-4", "0"]).is_err());
        assert!(parse(["-l", "--bind", " ", "0"]).is_err());
        assert!(parse(["host\nname", "80"]).is_err());
        assert!(parse(["-l", "--bind=", "127.0.0.1", "0"]).is_err());
    }

    #[test]
    fn reject_conflicting_missing_and_invalid_arguments() {
        for args in [
            "",
            "localhost",
            "localhost abc",
            "localhost 65536",
            "host 1 2",
            "-l",
            "-lp",
            "-lzp 1",
            "-k localhost 1",
            "-46l 0",
            "-p 0 localhost 1",
            "-ls 127.0.0.1 127.0.0.1 1",
            "-lp 1 -p 2",
            "-w0 host 1",
            "-q -1 host 1",
            "-q1.5 host 1",
            "-q1 -q2 host 1",
            "-l 0 -q",
            "-dq1 host 1",
            "-zq1 host 1",
            "-ulkq1 0",
            "--crlf=true host 1",
            "--stats=true host 1",
            "--trace=hex=1 host 1",
            "--help=short",
            "--version=",
            "-V=1",
            "-ls=127.0.0.1 0",
            "-uz localhost 1",
            "-W1 localhost 1",
            "-uW0 localhost 1",
            "-uW -1 localhost 1",
            "-uW1 -W2 localhost 1",
            "-w -1 host 1",
            "--port= -l",
            "--unknown",
            "-x",
        ] {
            assert!(parse(args.split_ascii_whitespace()).is_err(), "{args}");
        }
    }
}
