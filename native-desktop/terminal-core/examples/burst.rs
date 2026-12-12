use anyhow::{Context, Result, bail};
use relay_terminal_core::{Session, Size};
use std::{
    io::{BufWriter, Write},
    thread,
    time::{Duration, Instant},
};

const LINES: usize = 250_000;
const MARKER: &str = "__RELAY_BENCH_END__";

fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--produce") {
        let mut out = BufWriter::with_capacity(16 * 1024, std::io::stdout().lock());
        let ascii = std::env::args().nth(2).as_deref() == Some("--ascii");
        for line in 0..LINES {
            if ascii {
                writeln!(
                    out,
                    "\x1b[32mINFO\x1b[0m record {line} - terminal benchmark"
                )?;
                continue;
            }
            writeln!(
                out,
                "\x1b[32mINFO\x1b[0m record {line} — 東京 — terminal benchmark"
            )?;
        }
        writeln!(out, "{MARKER}")?;
        out.flush()?;
        return Ok(());
    }

    let executable = std::env::current_exe()?;
    let started = Instant::now();
    let mut producer_args = vec!["--produce".into()];
    if std::env::args().nth(1).as_deref() == Some("--ascii") {
        producer_args.push("--ascii".into());
    }
    let session = Session::open(
        executable
            .to_str()
            .context("Benchmark path must be UTF-8")?
            .into(),
        producer_args,
        std::env::current_dir()?.to_string_lossy().into_owned(),
        Size::checked(100, 28)?,
        25_000,
        None,
    )?;
    let mut cells = Vec::new();
    let mut revision = None;
    loop {
        if let Some(view) = session.try_snapshot(revision, &mut cells)?
            && revision != Some(view.revision)
        {
            revision = Some(view.revision);
            let contains_marker = cells.chunks_exact(view.columns).any(|row| {
                row.iter()
                    .take(MARKER.chars().count())
                    .map(|cell| cell.character)
                    .eq(MARKER.chars())
            });
            if contains_marker {
                let elapsed = started.elapsed();
                let stats = session.diagnostics();
                println!(
                    "{LINES} lines, {:.2} ms to final VT marker, {:.2} ms parsing, {:.0} bytes / {:.0} PTY reads, {} history rows",
                    elapsed.as_secs_f64() * 1000.0,
                    stats.vt_parse_milliseconds,
                    stats.pty_bytes_read,
                    stats.pty_reads,
                    view.history_size,
                );
                println!(
                    "{:.2} ms in PTY reads, {:.2} ms waiting for the grid lock",
                    stats.pty_read_milliseconds, stats.grid_lock_wait_milliseconds,
                );
                if view.history_size != 25_000 {
                    bail!("Unexpected history size: {}", view.history_size);
                }
                if session.find_latest("INFO RECORD").is_none() {
                    bail!("Case-insensitive history search missed a known record");
                }
                let mut scans = [0.0; 9];
                for elapsed in &mut scans {
                    let started = Instant::now();
                    if session
                        .find_latest("missing scrollback benchmark pattern")
                        .is_some()
                    {
                        bail!("Unexpected history match");
                    }
                    *elapsed = started.elapsed().as_secs_f64() * 1000.0;
                }
                scans.sort_unstable_by(f64::total_cmp);
                println!(
                    "Full scrollback search: {:.2} ms median",
                    scans[scans.len() / 2]
                );
                return Ok(());
            }
            if view.ended {
                bail!("PTY exited before the final marker was parsed");
            }
        }
        if started.elapsed() > Duration::from_secs(60) {
            bail!("Terminal burst timed out");
        }
        thread::sleep(Duration::from_millis(2));
    }
}
