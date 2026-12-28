//! Run with `cargo bench --frozen --bench cli -- --compare nc`.

use std::env;
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, TcpListener, TcpStream, UdpSocket};
use std::num::NonZeroU32;
use std::ops::Range;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const MIB: usize = 1024 * 1024;
const WARMUPS: usize = 2;
const SAMPLES: usize = 63;
const UDP_WARMUPS: usize = 100;
const UDP_SAMPLES: usize = 2001;
const TIMEOUT: Duration = Duration::from_secs(10);

#[path = "support/pipes.rs"]
mod pipes;
use pipes::wait;

fn sample(program: &OsStr, host: IpAddr, upload: &[u8], reply: &[u8]) -> io::Result<Duration> {
    let listener = TcpListener::bind((host, 0))?;
    listener.set_nonblocking(true)?;
    let mut child = Command::new(program)
        .args(["-n", "-N"])
        .arg(host.to_string())
        .arg(listener.local_addr()?.port().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let input = child.stdin.take().unwrap();
    let output = child.stdout.take().unwrap();
    thread::scope(move |scope| {
        let process = scope.spawn(move || wait(child, TIMEOUT));
        let socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if process.is_finished() {
                        process.join().unwrap()?;
                        return Err(io::Error::other("client exited before connecting"));
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                Err(e) => return Err(e),
            }
        };
        let result = exchange(socket, input, output, upload, reply);
        process.join().unwrap()?;
        result
    })
}

fn exchange(
    mut socket: TcpStream,
    mut input: impl Write + Send,
    mut output: impl Read + Send,
    upload: &[u8],
    reply: &[u8],
) -> io::Result<Duration> {
    socket.set_nonblocking(false)?;
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.set_write_timeout(Some(TIMEOUT))?;

    let elapsed = pipes::exchange(&mut input, &socket, &socket, &mut output, upload, reply)?;
    drop(input);
    socket.shutdown(Shutdown::Write)?;
    assert_eq!(socket.read(&mut [0])?, 0);
    assert_eq!(output.read(&mut [0])?, 0);
    Ok(elapsed)
}

struct UdpOptions {
    host: IpAddr,
    sessions: usize,
    timeout: Option<NonZeroU32>,
}

fn udp_session(
    programs: &[&OsStr],
    options: &UdpOptions,
    size: usize,
    session: usize,
    measured: Range<usize>,
    times: &mut [Vec<Duration>],
) -> io::Result<()> {
    let mut packet: Vec<_> = (0..=255u8).cycle().take(size).collect();
    let mut echo = vec![0; size];
    let mut received = [0; 1201];
    thread::scope(|scope| -> io::Result<()> {
        let mut clients = Vec::new();
        for program in programs {
            let peer = UdpSocket::bind((options.host, 0))?;
            peer.set_read_timeout(Some(TIMEOUT))?;
            peer.set_write_timeout(Some(TIMEOUT))?;
            let mut command = Command::new(program);
            command.args(["-n", "-u"]);
            if let Some(seconds) = options.timeout {
                command.arg("-w").arg(seconds.to_string());
            }
            let mut child = command
                .arg("-W")
                .arg(measured.end.to_string())
                .arg(options.host.to_string())
                .arg(peer.local_addr()?.port().to_string())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            let input = child.stdin.take().unwrap();
            let output = child.stdout.take().unwrap();
            let process = scope.spawn(move || wait(child, TIMEOUT * 3));
            clients.push((peer, input, output, process));
        }

        // One datagram in flight. Keep each process alive across all rounds.
        for round in 0..measured.end {
            let sequence = ((session as u64) << 32) | round as u64;
            packet[..8].copy_from_slice(&sequence.to_le_bytes());
            for index in 0..clients.len() {
                let i = (session + round + index) % clients.len();
                let (peer, input, output, _) = &mut clients[i];
                let start = Instant::now();
                input.write_all(&packet)?;
                let (n, from) = peer.recv_from(&mut received)?;
                assert_eq!(n, size);
                peer.send_to(&received[..n], from)?;
                output.read_exact(&mut echo)?;
                let elapsed = start.elapsed();
                assert!(
                    packet == received[..n] && packet == echo,
                    "UDP payload mismatch"
                );
                if measured.contains(&round) {
                    times[i].push(elapsed);
                }
            }
        }
        for (_, input, mut output, process) in clients {
            drop(input);
            assert_eq!(output.read(&mut [0])?, 0);
            process.join().unwrap()?;
        }
        Ok(())
    })
}

fn udp(programs: &[&OsStr], options: &UdpOptions, size: usize, bench: bool) -> io::Result<()> {
    let sessions = options.sessions;
    let mut times = vec![Vec::with_capacity(UDP_SAMPLES); programs.len()];
    for session in 0..sessions {
        // Vary ports and client processes without changing the total sample count.
        let share = |n: usize| n / sessions + usize::from(session < n % sessions);
        let measured = if bench {
            let warmups = share(UDP_WARMUPS);
            warmups..warmups + share(UDP_SAMPLES)
        } else {
            0..1
        };
        udp_session(programs, options, size, session, measured, &mut times)?;
    }
    for (program, mut samples) in programs.iter().zip(times) {
        let label = program.to_string_lossy();
        if !bench {
            println!("{label} UDP {size} B ... ok");
            continue;
        }
        assert_eq!(samples.len(), UDP_SAMPLES);
        samples.sort_unstable();
        let p50 = samples[UDP_SAMPLES / 2].as_secs_f64() * 1e6;
        let p95 = samples[(95 * UDP_SAMPLES).div_ceil(100) - 1].as_secs_f64() * 1e6;
        println!("{label} UDP {size} B n={UDP_SAMPLES} p50={p50:.2} us p95={p95:.2} us");
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let args: Vec<_> = env::args_os().collect();
    let bench = args.iter().any(|arg| arg == "--bench");
    let host = if args.iter().any(|arg| arg == "--ipv6") {
        IpAddr::V6(Ipv6Addr::LOCALHOST)
    } else {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    };
    let mut options = UdpOptions {
        host,
        sessions: 1,
        timeout: None,
    };
    let mut programs = vec![OsStr::new(env!("CARGO_BIN_EXE_nn"))];
    for (i, arg) in args.iter().enumerate() {
        if arg == "--udp-sessions" {
            options.sessions = args
                .get(i + 1)
                .and_then(|s| s.to_str()?.parse().ok())
                .filter(|n| (1..=UDP_WARMUPS).contains(n))
                .ok_or_else(|| {
                    io::Error::other(format!("expected --udp-sessions 1..={UDP_WARMUPS}"))
                })?;
        } else if arg == "--udp-timeout" {
            let seconds = args
                .get(i + 1)
                .and_then(|s| s.to_str()?.parse().ok())
                .ok_or_else(|| io::Error::other("expected --udp-timeout SECONDS (positive)"))?;
            options.timeout = Some(seconds);
        } else if arg == "--compare" {
            let other = args
                .get(i + 1)
                .filter(|path| !path.as_encoded_bytes().starts_with(b"--"));
            programs.push(other.ok_or_else(|| io::Error::other("expected --compare PROGRAM"))?);
        }
    }
    if bench {
        let timeout = options
            .timeout
            .map_or("off".to_owned(), |s| format!("{s}s"));
        println!(
            "UDP host={host} sessions={} idle timeout={timeout}",
            options.sessions
        );
    }
    udp(&programs, &options, 64, bench)?;
    udp(&programs, &options, 1200, bench)?;
    if args.iter().any(|arg| arg == "--udp") {
        return Ok(());
    }
    let upload: Vec<_> = (0..=255u8).cycle().take(8 * MIB).collect();
    let reply: Vec<_> = upload.iter().rev().copied().collect();
    let rounds = if bench { WARMUPS + SAMPLES } else { 1 };
    for (name, download) in [("send", &[][..]), ("duplex", &reply[..])] {
        let mut times = vec![Vec::new(); programs.len()];
        for round in 0..rounds {
            // Rotate which executable goes first to reduce order bias.
            for index in 0..programs.len() {
                let i = (index + round) % programs.len();
                let elapsed = sample(programs[i], host, &upload, download)?;
                if round >= WARMUPS {
                    times[i].push(elapsed);
                }
            }
        }
        for (program, mut samples) in programs.iter().zip(times) {
            let label = program.to_string_lossy();
            if !bench {
                println!("{label} {name} ... ok");
                continue;
            }
            samples.sort_unstable();
            let median = samples[SAMPLES / 2].as_secs_f64();
            let p95 = samples[(95 * SAMPLES).div_ceil(100) - 1].as_secs_f64();
            let mib = (upload.len() + download.len()) / MIB;
            println!(
                "{label} {name} n={SAMPLES} p50={:.2} ms p95={:.2} ms {:.1} MiB/s",
                median * 1e3,
                p95 * 1e3,
                mib as f64 / median
            );
        }
    }
    Ok(())
}
