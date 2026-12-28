use std::io::{self, Write};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum Flag {
    Udp,
    Listen,
    KeepOpen,
    Broadcast,
    Ipv4,
    Ipv6,
    Numeric,
    Detach,
    Crlf,
    Shutdown,
    Zero,
    Stats,
    Tls,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Parameter {
    Port,
    Bind,
    Timeout,
    QuitAfter,
    RecvLimit,
    MaxClients,
    Cert,
    Key,
    Ca,
    ServerName,
    Alpn,
}

impl Parameter {
    pub(super) fn metavar(self) -> &'static str {
        match self {
            Self::Port => "PORT",
            Self::Bind => "ADDRESS",
            Self::Timeout | Self::QuitAfter => "SEC",
            Self::RecvLimit | Self::MaxClients => "N",
            Self::Cert | Self::Key | Self::Ca => "FILE",
            Self::ServerName => "NAME",
            Self::Alpn => "PROTOCOL",
        }
    }

    pub(super) fn looks_like_value(self, word: &str) -> bool {
        match word.as_bytes() {
            [] => false,
            // Let the numeric parser explain why a negative value is invalid.
            [b'-', b'0'..=b'9', ..] => matches!(
                self,
                Self::Port | Self::Timeout | Self::QuitAfter | Self::RecvLimit | Self::MaxClients
            ),
            [b'-', ..] => false,
            _ => true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Action {
    Switch(Flag),
    Required(Parameter),
    Verbose,
    Trace,
    Help,
    Version,
}

enum Names {
    Short(char),
    Long(&'static str),
    Both(char, &'static str),
}

struct Spec(Names, Action, &'static str);

use Action::{Help, Required, Switch, Trace, Verbose, Version};
use Flag::*;
use Names::{Both, Long, Short};
use Parameter::*;

// The spelling, value syntax and help for each option live together.
const CONNECTION: &[Spec] = &[
    Spec(
        Both('l', "listen"),
        Switch(Listen),
        "Listen on 0.0.0.0 by default (:: with -6)",
    ),
    Spec(
        Both('k', "keep-open"),
        Switch(KeepOpen),
        "Keep listening after clients disconnect (with -l)",
    ),
    Spec(
        Long("broadcast"),
        Switch(Broadcast),
        "Send stdin to all concurrent TCP clients (with -l)",
    ),
    Spec(
        Long("max-clients"),
        Required(MaxClients),
        "Limit concurrent broadcast clients (default: 32)",
    ),
    Spec(
        Both('p', "port"),
        Required(Port),
        "Listening port (0 lets the OS choose)",
    ),
    Spec(
        Both('s', "bind"),
        Required(Bind),
        "Local address for -l (use 127.0.0.1 for local use)",
    ),
    Spec(Both('u', "udp"), Switch(Udp), "Use UDP (default: TCP)"),
    Spec(Both('4', "ipv4"), Switch(Ipv4), "Use only IPv4 addresses"),
    Spec(Both('6', "ipv6"), Switch(Ipv6), "Use only IPv6 addresses"),
    Spec(Short('n'), Switch(Numeric), "Require a numeric IP address"),
    Spec(
        Both('z', "zero"),
        Switch(Zero),
        "Test a TCP connection without transferring data",
    ),
];

const TRANSFER: &[Spec] = &[
    Spec(Short('d'), Switch(Detach), "Do not read stdin"),
    Spec(
        Both('C', "crlf"),
        Switch(Crlf),
        "Convert outgoing LF to CRLF, keeping existing CRLF",
    ),
    Spec(
        Short('N'),
        Switch(Shutdown),
        "Close the TCP write half on stdin EOF",
    ),
    Spec(
        Both('q', "quit-after"),
        Required(QuitAfter),
        "Wait up to SEC after stdin EOF (0 exits, TCP sets -N)",
    ),
    Spec(
        Both('w', "timeout"),
        Required(Timeout),
        if cfg!(feature = "tls") {
            "Connect, TLS handshake and idle timeout in seconds"
        } else {
            "Connect and idle timeout in seconds (positive only)"
        },
    ),
    Spec(
        Both('W', "recv-limit"),
        Required(RecvLimit),
        "End a UDP transfer after N received datagrams",
    ),
];

const TLS: &[Spec] = &[
    Spec(
        Long("tls"),
        Switch(Tls),
        "Verify TLS over TCP (handshake timeout: 10s)",
    ),
    Spec(
        Long("cert"),
        Required(Cert),
        "Server certificate chain in PEM format (-l)",
    ),
    Spec(
        Long("key"),
        Required(Key),
        "Unencrypted PEM private key (-l)",
    ),
    Spec(
        Long("ca"),
        Required(Ca),
        "Trust only this PEM CA bundle (client)",
    ),
    Spec(
        Long("server-name"),
        Required(ServerName),
        "Verify this name and use it for SNI (client)",
    ),
    Spec(
        Long("alpn"),
        Required(Alpn),
        "Require this application protocol",
    ),
];

const OUTPUT: &[Spec] = &[
    Spec(
        Both('v', "verbose"),
        Verbose,
        "Show connections on stderr (-vv adds debug logs)",
    ),
    Spec(
        Long("trace"),
        Trace,
        "Trace plaintext on stderr as escaped text or hex",
    ),
    Spec(
        Long("stats"),
        Switch(Stats),
        "Report byte counts per transfer on stderr",
    ),
    Spec(Both('h', "help"), Help, "Show this help"),
    Spec(Both('V', "version"), Version, "Show the version"),
];

const GROUPS: &[(&str, &[Spec])] = &[
    ("Connection", CONNECTION),
    ("Transfer", TRANSFER),
    ("TLS", TLS),
    ("Output", OUTPUT),
];

fn specs() -> impl Iterator<Item = &'static Spec> {
    GROUPS.iter().flat_map(|(_, entries)| entries.iter())
}

pub(super) fn short(flag: char) -> Option<Action> {
    specs().find_map(|Spec(names, action, _)| match names {
        Short(c) | Both(c, _) if *c == flag => Some(*action),
        _ => None,
    })
}

pub(super) fn long(name: &str) -> Option<Action> {
    specs().find_map(|Spec(names, action, _)| match names {
        Long(s) | Both(_, s) if *s == name => Some(*action),
        _ => None,
    })
}

impl Spec {
    fn label(&self) -> String {
        let mut label = match self.0 {
            Short(c) => format!("-{c}"),
            Long(s) => format!("    --{s}"),
            Both(c, s) => format!("-{c}, --{s}"),
        };
        match self.1 {
            Required(param) => {
                label.push(' ');
                label.push_str(param.metavar());
            }
            Trace => label.push_str("[=text|hex]"),
            Switch(_) | Verbose | Help | Version => {}
        }
        label
    }
}

pub fn write_help(mut out: impl Write) -> io::Result<()> {
    writeln!(out, "netnyan - exchange bytes over TCP or UDP\n")?;
    writeln!(out, "Usage:")?;
    writeln!(out, "  nn [OPTIONS] HOST PORT")?;
    writeln!(out, "  nn -l [OPTIONS] [ADDRESS] PORT")?;
    writeln!(out, "  nn -l [OPTIONS] [-s ADDRESS] -p PORT")?;
    let width = specs().map(|spec| spec.label().len()).max().unwrap_or(0);
    for (title, entries) in GROUPS {
        if !cfg!(feature = "tls") && *title == "TLS" {
            continue;
        }
        writeln!(out, "\n{title}:")?;
        for spec @ Spec(_, _, description) in *entries {
            writeln!(out, "  {:width$}  {description}", spec.label())?;
        }
    }
    writeln!(
        out,
        "\nBroadcast starts at the first client and ends when the last leaves.\n\
         With -k it keeps listening and discards input between groups."
    )?;
    writeln!(
        out,
        "\nCombine flags (-lk), attach values (-w3, --timeout=3) or use -- to end options."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn option_names_are_unique_and_resolve_to_their_declared_actions() {
        let mut short_names = HashSet::new();
        let mut long_names = HashSet::new();
        for Spec(names, action, _) in specs() {
            if let Short(c) | Both(c, _) = names {
                assert!(short_names.insert(c), "duplicate -{c}");
                assert_eq!(short(*c), Some(*action));
            }
            if let Long(s) | Both(_, s) = names {
                assert!(long_names.insert(s), "duplicate --{s}");
                assert_eq!(long(s), Some(*action));
            }
        }
    }

    #[test]
    fn help_propagates_write_errors() {
        let err = write_help(&mut [0; 16][..]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WriteZero);
    }
}
